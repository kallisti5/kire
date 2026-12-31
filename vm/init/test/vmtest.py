#!/usr/bin/env python3
"""Drive kire-init in real QEMU VMs: the host side of the design's
contract, minimal, for testing the guest init without kire.

    vmtest.py --kit DIR --initramfs FILE --work DIR [test ...]

DIR holds `kernel`; FILE is an initramfs made with vm/mkinitramfs.sh.
Runs every test when none is named. Needs qemu-system-x86_64 and /dev/kvm
(falls back to TCG). Downloads alpine:3.20 (linux/amd64) from Docker Hub
once into WORK/blobs.
"""

import argparse
import base64
import gzip
import io
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import tarfile
import threading
import time
import urllib.request

ARGS = None
VMS = []  # every QEMU started by the current test, killed when it ends


def log(*a):
    print(*a, file=sys.stderr, flush=True)


# --- disks -----------------------------------------------------------------

def have_qemu_img():
    return shutil.which("qemu-img") is not None


def make_disk(path, size, backing=None):
    """qcow2 when qemu-img exists, else a sparse raw file (copy of backing)."""
    if have_qemu_img():
        cmd = ["qemu-img", "create", "-q", "-f", "qcow2"]
        if backing:
            cmd += ["-b", os.path.abspath(backing), "-F", "qcow2"]
        subprocess.check_call(cmd + [path, str(size)])
        return "qcow2"
    if backing:
        subprocess.check_call(["cp", "--sparse=always", backing, path])
    else:
        with open(path, "wb") as f:
            f.truncate(size)
    return "raw"


def config_block(path, cfg):
    data = json.dumps(cfg).encode()
    blob = b"KIRECFG1" + struct.pack("<I", len(data)) + data
    blob += b"\0" * (-len(blob) % 512)
    with open(path, "wb") as f:
        f.write(blob)


# --- the VM ----------------------------------------------------------------

class VM:
    """One QEMU run. disks: list of (path, format, readonly) for vda, vdc…
    (vdb, the config block, is inserted automatically). shares: list of
    (tag, host dir, readonly) exported over virtio-9p, as kire does."""

    def __init__(self, name, cfg, disks, network=True, tty=False, shares=()):
        self.dir = os.path.join(ARGS.work, "run", name)
        shutil.rmtree(self.dir, ignore_errors=True)
        os.makedirs(self.dir)
        config_block(os.path.join(self.dir, "config.raw"), cfg)
        accel = os.environ.get("KIRE_TEST_ACCEL") or ("kvm" if os.access("/dev/kvm", os.W_OK) else "tcg")
        cmd = [
            "qemu-system-x86_64", "-nodefaults", "-no-user-config", "-nographic",
            "-no-reboot", "-accel", accel, "-cpu", "max", "-M", "q35",
            "-m", "512M", "-smp", "2",
            "-kernel", os.path.join(ARGS.kit, "kernel"), "-initrd", ARGS.initramfs,
            "-append", "console=hvc0 quiet panic=-1 rdinit=/init",
        ]
        all_disks = [disks[0], (os.path.join(self.dir, "config.raw"), "raw", True)] + disks[1:]
        for i, (path, fmt, ro) in enumerate(all_disks):
            d = "vd" + chr(ord("a") + i)
            opt = "if=none,id=%s,file=%s,format=%s,file.locking=off" % (d, path, fmt)
            if ro:
                opt += ",readonly=on"
            cmd += ["-drive", opt, "-device", "virtio-blk-pci,drive=" + d]
        for i, (tag, path, ro) in enumerate(shares):
            fsdev = "local,id=fs%d,path=%s,security_model=none,multidevs=remap" % (i, path)
            if ro:
                fsdev += ",readonly=on"
            cmd += ["-fsdev", fsdev, "-device", "virtio-9p-pci,fsdev=fs%d,mount_tag=%s" % (i, tag)]
        cmd += ["-device", "virtio-serial-pci"]
        self.socks = {}
        for port in ["ctl", "stdout", "stderr", "stdin"]:
            p = os.path.join(self.dir, port + ".sock")
            self.socks[port] = p
            cmd += ["-chardev", "socket,id=%s,path=%s,server=on,wait=off" % (port, p),
                    "-device", "virtserialport,chardev=%s,name=kire.%s" % (port, port)]
        cmd += ["-chardev", "file,id=con,path=%s" % os.path.join(self.dir, "vm.log"),
                "-device", "virtconsole,chardev=con"]
        if network:
            cmd += ["-netdev", "user,id=n0", "-device", "virtio-net-pci,netdev=n0"]
        cmd += ["-device", "virtio-rng-pci"]
        if os.environ.get("KIRE_VM_DEBUG"):
            cmd += ["-serial", "stdio"]
        self.msgs = []
        self.out = {"stdout": b"", "stderr": b""}
        self.lock = threading.Condition()
        self.qemu = subprocess.Popen(cmd, stdin=subprocess.DEVNULL)
        VMS.append(self.qemu)
        self.conns = {}
        for port, p in self.socks.items():
            self.conns[port] = self._connect(p)
        threading.Thread(target=self._read_ctl, daemon=True).start()
        for port in ["stdout", "stderr"]:
            threading.Thread(target=self._read_out, args=(port,), daemon=True).start()

    def _connect(self, path):
        deadline = time.time() + 10
        while True:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(path)
                return s
            except OSError:
                if time.time() > deadline or self.qemu.poll() is not None:
                    raise
                time.sleep(0.02)

    def _read_ctl(self):
        f = self.conns["ctl"].makefile("rb")
        for line in f:
            m = json.loads(line)
            if m.get("t") == "log":
                log("   [guest log]", m.get("msg"))
            with self.lock:
                self.msgs.append(m)
                self.lock.notify_all()

    def _read_out(self, port):
        s = self.conns[port]
        while True:
            try:
                b = s.recv(65536)
            except OSError:
                return
            if not b:
                return
            with self.lock:
                self.out[port] += b
                self.lock.notify_all()

    def send(self, **m):
        self.conns["ctl"].sendall(json.dumps(m).encode() + b"\n")

    def stdin(self, data):
        self.conns["stdin"].sendall(data)

    def wait_msg(self, pred, timeout=60):
        deadline = time.time() + timeout
        with self.lock:
            while True:
                for m in self.msgs:
                    if pred(m):
                        return m
                left = deadline - time.time()
                if left <= 0 or (self.qemu.poll() is not None and not self.lock.wait(0.2)):
                    raise AssertionError("timeout waiting for a message; got %r\n%s" % (self.msgs, self.tail()))
                self.lock.wait(min(left, 0.2))

    def wait_type(self, t, timeout=60):
        """The first message of type t (or an error, which ends the wait)."""
        return self.wait_msg(lambda m: m.get("t") in (t, "error"), timeout)

    def finish(self, timeout=120):
        try:
            self.qemu.wait(timeout)
        except subprocess.TimeoutExpired:
            self.qemu.kill()
            raise AssertionError("QEMU did not exit\n" + self.tail())
        time.sleep(0.2)  # let reader threads drain
        return self.msgs

    def tail(self):
        try:
            with open(os.path.join(self.dir, "vm.log"), "rb") as f:
                return f.read()[-3000:].decode(errors="replace")
        except OSError:
            return ""


def expect(cond, what, vm=None):
    if not cond:
        raise AssertionError(what + ("\n--- vm.log tail:\n" + vm.tail() if vm else ""))


def exit_code(vm):
    m = vm.wait_type("exit")
    expect(m["t"] == "exit", "expected exit, got %r" % m, vm)
    return m["code"]


# --- alpine ------------------------------------------------------------------

def fetch_image(repo, tag):
    """Layer blobs of repo:tag (linux/amd64) from Docker Hub, cached.
    Returns [(path, media_type)]."""
    d = os.path.join(ARGS.work, "blobs")
    os.makedirs(d, exist_ok=True)
    marker = os.path.join(d, "%s-%s-amd64.json" % (repo.replace("/", "_"), tag))
    if os.path.exists(marker):
        return json.load(open(marker))
    tok = json.load(urllib.request.urlopen(
        "https://auth.docker.io/token?service=registry.docker.io&scope=repository:%s:pull" % repo))["token"]

    def get(path, accept=None):
        req = urllib.request.Request("https://registry-1.docker.io/v2/%s/%s" % (repo, path))
        req.add_header("Authorization", "Bearer " + tok)
        if accept:
            req.add_header("Accept", accept)
        return urllib.request.urlopen(req)

    idx = json.load(get("manifests/" + tag, "application/vnd.oci.image.index.v1+json,"
                        "application/vnd.docker.distribution.manifest.list.v2+json"))
    dig = [m["digest"] for m in idx["manifests"]
           if m["platform"]["os"] == "linux" and m["platform"]["architecture"] == "amd64"][0]
    man = json.load(get("manifests/" + dig, "application/vnd.oci.image.manifest.v1+json,"
                        "application/vnd.docker.distribution.manifest.v2+json"))
    out = []
    for layer in man["layers"]:
        path = os.path.join(d, layer["digest"].split(":")[1])
        if not os.path.exists(path):
            with get("blobs/" + layer["digest"]) as r, open(path + ".tmp", "wb") as f:
                shutil.copyfileobj(r, f)
            os.rename(path + ".tmp", path)
        out.append([path, layer["mediaType"]])
    with open(marker, "w") as f:
        json.dump(out, f)
    return out


def fetch_alpine():
    path, media = fetch_image("library/alpine", "3.20")[0]
    return path + "\n" + media


def unpack_image(name, layers):
    img = os.path.join(ARGS.work, name + ".img")
    if os.path.exists(img):
        os.unlink(img)
    make_disk(img, 64 << 30)
    disks = [(img, disk_fmt(), False)] + [(p, "raw", True) for p, _ in layers]
    cfg = {"mode": "unpack", "layers": [{"dev": "vd" + chr(ord("c") + i), "media_type": m}
                                        for i, (_, m) in enumerate(layers)]}
    t = time.time()
    vm = VM(name + "-unpack", cfg, disks, network=False)
    m = vm.wait_type("done", 300)
    vm.finish()
    expect(m["t"] == "done", "unpack %s: %r" % (name, m), vm)
    log("   %s: %d layers unpacked in %.1fs" % (name, len(layers), time.time() - t))
    return img


def test_python_image():
    """A real multi-layer image."""
    img = unpack_image("python", fetch_image("library/python", "3.12-alpine"))
    disk = os.path.join(ARGS.work, "python-run.disk")
    if os.path.exists(disk):
        os.unlink(disk)
    make_disk(disk, 4 << 30, backing=img)
    vm = VM("python-run", run_cfg(["python3", "-c", "import ssl, sqlite3; print(6*7)"]),
            [(disk, disk_fmt(), False)])
    code = exit_code(vm)
    vm.finish()
    expect(code == 0 and vm.out["stdout"] == b"42\n", "python: %r %r" % (code, vm.out), vm)


def test_debian_image():
    img = unpack_image("debian", fetch_image("library/debian", "bookworm-slim"))
    disk = os.path.join(ARGS.work, "debian-run.disk")
    if os.path.exists(disk):
        os.unlink(disk)
    make_disk(disk, 4 << 30, backing=img)
    vm = VM("debian-run", run_cfg(["/bin/bash", "-c", "cat /etc/debian_version; ls -l /proc/self/fd/ >/dev/null; "
                                   "echo <(true); su -s /bin/sh nobody -c 'id -un'; getent hosts localhost"]),
            [(disk, disk_fmt(), False)])
    code = exit_code(vm)
    vm.finish()
    out = vm.out["stdout"]
    expect(code == 0 and out.startswith(b"12.") and b"/dev/fd/" in out and b"nobody\n" in out,
           "debian: %r %r" % (code, vm.out), vm)


def test_debian_symlinks():
    """debian:bookworm-slim has /var/run -> /run (absolute). A volume or a
    WORKDIR under it must land in the container's /run, not init's; a
    symlinked /etc/resolv.conf is mounted over at its target and kept."""
    layers = fetch_image("library/debian", "bookworm-slim")
    extra = os.path.join(ARGS.work, "resolv-link.tar")
    bio = io.BytesIO()
    with tarfile.open(fileobj=bio, mode="w") as t:
        ti = tarfile.TarInfo("etc/resolv.conf")
        ti.type = tarfile.SYMTYPE
        ti.linkname = "/run/resolvconf/resolv.conf"
        t.addfile(ti)
    with open(extra, "wb") as f:
        f.write(bio.getvalue())
    img = unpack_image("debian-links", layers + [[extra, "application/vnd.oci.image.layer.v1.tar"]])
    vol = os.path.join(ARGS.work, "vol-varrun.raw")
    data = tar_bytes({"keep": b"from the volume\n"})
    with open(vol, "wb") as f:
        f.write(data)
        f.truncate(len(data) + (16 << 20))
    disk = os.path.join(ARGS.work, "debian-links.disk")
    if os.path.exists(disk):
        os.unlink(disk)
    make_disk(disk, 4 << 30, backing=img)
    script = ("readlink /var/run; pwd; ls -d /run/w; cat /var/run/app/keep /run/app/keep; "
              "readlink /etc/resolv.conf; cat /etc/resolv.conf")
    vm = VM("debian-links", run_cfg(["/bin/sh", "-c", script], cwd="/var/run/w",
                                    volumes=[{"dev": "vdc", "target": "/var/run/app", "readonly": True}]),
            [(disk, disk_fmt(), False), (vol, "raw", True)])
    code = exit_code(vm)
    vm.finish()
    want = (b"/run\n/run/w\n/run/w\nfrom the volume\nfrom the volume\n"
            b"/run/resolvconf/resolv.conf\nnameserver 10.0.2.3\n")
    expect(code == 0 and vm.out["stdout"] == want, "debian links: %r %r" % (code, vm.out), vm)
    # The image's link is still there on the next boot of the same disk.
    vm = VM("debian-links2", run_cfg(["readlink", "/etc/resolv.conf"]), [(disk, disk_fmt(), False)])
    exit_code(vm)
    vm.finish()
    expect(vm.out["stdout"] == b"/run/resolvconf/resolv.conf\n", "link after reboot: %r" % vm.out, vm)


def test_unpack_bad_gzip():
    """A gzip layer whose tar ends cleanly but whose CRC is wrong fails."""
    good = gzip.compress(tar_bytes({"f": b"x" * 5000}))
    bad = bytearray(good)
    bad[-6] ^= 1  # inside the CRC-32 trailer
    p = os.path.join(ARGS.work, "badcrc.tar.gz")
    with open(p, "wb") as f:
        f.write(bad)
    img = os.path.join(ARGS.work, "badcrc.img")
    if os.path.exists(img):
        os.unlink(img)
    make_disk(img, 1 << 30)
    vm = VM("badcrc", {"mode": "unpack", "layers": [
        {"dev": "vdc", "media_type": "application/vnd.oci.image.layer.v1.tar+gzip"}]},
        [(img, disk_fmt(), False), (p, "raw", True)], network=False)
    m = vm.wait_type("done")
    vm.finish()
    expect(m["t"] == "error" and "gzip" in m.get("msg", ""), "bad CRC accepted: %r" % m, vm)


def test_unpack_uuid():
    """"uuid" fixes the filesystem UUID and hash seed."""
    if not shutil.which("dumpe2fs"):
        log("   (skipped: needs dumpe2fs)")
        return
    path, media = fetch_alpine().split("\n")
    uuid = "0123abcd-4567-89ab-cdef-0123456789ab"
    img = os.path.join(ARGS.work, "uuid.img")
    with open(img, "wb") as f:
        f.truncate(0)
        f.truncate(1 << 30)
    vm = VM("uuid", {"mode": "unpack", "uuid": uuid, "layers": [{"dev": "vdc", "media_type": media}]},
            [(img, "raw", False), (path, "raw", True)], network=False)
    m = vm.wait_type("done")
    vm.finish()
    expect(m["t"] == "done", "unpack with uuid: %r" % m, vm)
    out = subprocess.run(["dumpe2fs", "-h", img], capture_output=True, text=True).stdout
    expect("Filesystem UUID:          " + uuid in out and "Directory Hash Seed:      " + uuid in out,
           "uuid: %s" % out[:800])


def image_disk():
    """The alpine image disk, made by unpack mode (test_unpack)."""
    p = os.path.join(ARGS.work, "alpine.img")
    if not os.path.exists(p):
        test_unpack()
    return p


def disk_fmt():
    return "qcow2" if have_qemu_img() else "raw"


def container_disk(name):
    p = os.path.join(ARGS.work, name + ".disk")
    if os.path.exists(p):
        os.unlink(p)
    make_disk(p, 4 << 30, backing=image_disk())
    return p


def run_cfg(argv, **kw):
    cfg = {"mode": "run", "argv": argv,
           "env": [["PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"]],
           "cwd": "/", "user": "", "hostname": "3f2a9c1b0d4e", "tty": False, "stdin": False,
           "rows": 24, "cols": 80, "network": "user", "dns": ["10.0.2.3"], "volumes": [],
           "keep_running": False}
    cfg.update(kw)
    return cfg


def run(name, argv, extra_disks=(), shares=(), **kw):
    cfg = run_cfg(argv, **kw)
    disk = container_disk(name)
    return VM(name, cfg, [(disk, disk_fmt(), False)] + list(extra_disks),
              network=cfg["network"] == "user", shares=shares)


# --- tests -------------------------------------------------------------------

def test_unpack():
    path, media = fetch_alpine().split("\n")
    out = os.path.join(ARGS.work, "alpine.img")
    tmp = out + ".tmp"
    if os.path.exists(tmp):
        os.unlink(tmp)
    fmt = make_disk(tmp, 64 << 30)
    t = time.time()
    vm = VM("unpack", {"mode": "unpack", "layers": [{"dev": "vdc", "media_type": media}]},
            [(tmp, fmt, False), (path, "raw", True)], network=False)
    vm.wait_type("done", 120)
    vm.finish()
    expect(vm.msgs[-1]["t"] == "done", "unpack: %r" % vm.msgs, vm)
    os.rename(tmp, out)
    log("   unpack took %.1fs" % (time.time() - t))


def test_unpack_nomkfs():
    """mkfs:false never formats: a blank vda is an error."""
    blank = os.path.join(ARGS.work, "blank.img")
    if os.path.exists(blank):
        os.unlink(blank)
    make_disk(blank, 1 << 30)
    path, media = fetch_alpine().split("\n")
    vm = VM("nomkfs", {"mode": "unpack", "mkfs": False, "layers": [{"dev": "vdc", "media_type": media}]},
            [(blank, disk_fmt(), False), (path, "raw", True)], network=False)
    m = vm.wait_type("done")
    vm.finish()
    expect(m["t"] == "error" and "mkfs" in m["msg"], "mkfs:false: %r" % m, vm)
    with open(blank, "rb") as f:
        expect(f.read(4096) == bytes(4096), "blank disk was written")


def test_basic():
    vm = run("basic", ["/bin/sh", "-c", "echo hi; echo err >&2; exit 3"])
    code = exit_code(vm)
    vm.finish()
    expect(code == 3, "exit code %r" % code, vm)
    expect(vm.out["stdout"] == b"hi\n", "stdout %r" % vm.out["stdout"], vm)
    expect(vm.out["stderr"] == b"err\n", "stderr %r" % vm.out["stderr"], vm)
    types = [m["t"] for m in vm.msgs]
    expect(types[:2] == ["ready", "started"], "messages %r" % types, vm)


def test_proc_init_hidden():
    """Container processes cannot escape /newroot via /proc/1/root."""
    vm = run("proc-init", ["/bin/sh", "-c",
                           "cat /proc/1/root/init >/dev/null 2>&1 && echo escaped || echo blocked"])
    code = exit_code(vm)
    vm.finish()
    expect(code == 0 and vm.out["stdout"] == b"blocked\n",
           "proc/1/root: %r %r" % (code, vm.out), vm)


def test_notfound():
    vm = run("notfound", ["no-such-command"])
    m = vm.wait_type("error")
    vm.finish()
    expect(m.get("kind") == "notfound", "error %r" % m, vm)


def test_tty():
    vm = run("tty", ["/bin/sh", "-c", "ls --color=always /; tty; stty size"], tty=True,
             rows=40, cols=120)
    code = exit_code(vm)
    vm.finish()
    out = vm.out["stdout"]
    expect(code == 0, "exit %r" % code, vm)
    expect(b"\x1b[" in out, "no colour in %r" % out, vm)
    expect(b"/dev/pts/0" in out, "not a pty: %r" % out, vm)
    expect(b"40 120" in out, "winsize: %r" % out, vm)
    expect(b"\r\n" in out, "no tty line discipline: %r" % out, vm)


def test_user():
    vm = run("user", ["id"], user="nobody")
    code = exit_code(vm)
    vm.finish()
    expect(code == 0 and vm.out["stdout"].startswith(b"uid=65534(nobody) gid=65534(nobody)"),
           "id: %r" % vm.out["stdout"], vm)


def test_network():
    vm = run("net", ["/bin/sh", "-c", "hostname; cat /etc/resolv.conf; wget -qO- http://example.com | head -c 2000"])
    code = exit_code(vm, )
    vm.finish()
    out = vm.out["stdout"]
    expect(code == 0, "exit %r stderr %r" % (code, vm.out["stderr"]), vm)
    expect(out.startswith(b"3f2a9c1b0d4e\nnameserver 10.0.2.3\n"), "hostname/dns: %r" % out[:200], vm)
    expect(b"Example Domain" in out, "wget: %r" % out[:300], vm)


def test_network_none():
    vm = run("nonet", ["/bin/sh", "-c", "ip addr 2>/dev/null || ifconfig -a; ping -c1 -W1 127.0.0.1 >/dev/null && echo lo-ok"],
             network="none")
    code = exit_code(vm)
    vm.finish()
    out = vm.out["stdout"]
    expect(b"eth0" not in out and b"lo-ok" in out, "network none: %r" % out, vm)


def test_exec_and_signal():
    vm = run("exec", ["sleep", "30"])
    vm.wait_type("started")
    vm.send(t="exec", id="e1", argv=["/bin/sh", "-c", "echo out; echo err >&2; ps -o pid,args; cat; exit 7"],
            env=[["PATH", "/bin:/usr/bin"]], cwd="/tmp", user="", tty=False)
    vm.wait_type("exec_started")
    vm.send(t="exec_stdin", id="e1", data=base64.b64encode(b"via stdin\n").decode())
    vm.send(t="exec_stdin_eof", id="e1")
    m = vm.wait_type("exec_exit")
    expect(m.get("code") == 7, "exec exit %r" % m, vm)
    outs = {1: b"", 2: b""}
    for x in vm.msgs:
        if x["t"] == "exec_out":
            outs[x["fd"]] += base64.b64decode(x["data"])
    expect(outs[1].startswith(b"out\n") and b"sleep 30" in outs[1] and outs[1].endswith(b"via stdin\n"),
           "exec stdout %r" % outs[1], vm)
    expect(outs[2] == b"err\n", "exec stderr %r" % outs[2], vm)
    # exec with a tty
    vm.send(t="exec", id="e2", argv=["tty"], tty=True)
    m = vm.wait_msg(lambda m: m.get("t") == "exec_exit" and m.get("id") == "e2")
    t2 = b"".join(base64.b64decode(x["data"]) for x in vm.msgs if x["t"] == "exec_out" and x["id"] == "e2")
    expect(m["code"] == 0 and t2.startswith(b"/dev/pts/"), "exec tty %r %r" % (m, t2), vm)
    vm.send(t="exec", id="e3", argv=["nope"])
    m = vm.wait_msg(lambda m: m.get("t") == "exec_exit" and m.get("id") == "e3")
    expect(m["code"] == 127, "exec notfound %r" % m, vm)
    t = time.time()
    vm.send(t="signal", sig=15)
    code = exit_code(vm)
    vm.finish()
    expect(code == 143 and time.time() - t < 5, "SIGTERM: exit %r" % code, vm)


def test_stdin():
    vm = run("stdin", ["/bin/sh", "-c", "cat; echo done"], stdin=True)
    vm.wait_type("started")
    vm.stdin(b"line1\nline2\n")
    time.sleep(0.3)
    vm.send(t="stdin_eof")
    code = exit_code(vm)
    vm.finish()
    expect(code == 0 and vm.out["stdout"] == b"line1\nline2\ndone\n", "stdin: %r" % vm.out["stdout"], vm)


def test_stdin_bytes():
    """Write stdin right after ready (before started), big, with a byte
    count on stdin_eof: every byte must arrive."""
    data = b"".join(b"%d\n" % i for i in range(1, 100001))
    vm = run("stdinbytes", ["wc", "-l"], stdin=True)
    vm.wait_type("ready")
    vm.stdin(data)
    vm.send(t="stdin_eof", bytes=len(data))
    code = exit_code(vm)
    vm.finish()
    expect(code == 0 and vm.out["stdout"].strip() == b"100000", "wc: %r" % vm.out, vm)
    vm = run("stdinsmall", ["cat"], stdin=True)
    vm.wait_type("ready")
    vm.stdin(b"piped\n")
    vm.send(t="stdin_eof", bytes=6)
    exit_code(vm)
    vm.finish()
    expect(vm.out["stdout"] == b"piped\n", "cat: %r" % vm.out, vm)


def test_build_noop_and_workdir():
    """RUN true → empty layer; a missing cwd is created owned by the user."""
    for name, argv, user, cwd in [("noop", ["true"], "", "/"),
                                  ("wd", ["/bin/sh", "-c", "touch f && stat -c '%U %a' . && pwd"],
                                   "nobody", "/home/nobody/work")]:
        layer = os.path.join(ARGS.work, "layer-%s.raw" % name)
        scratch = os.path.join(ARGS.work, "scratch-%s.disk" % name)
        for p in (layer, scratch):
            if os.path.exists(p):
                os.unlink(p)
        with open(layer, "wb") as f:
            f.truncate(64 << 20)
        sfmt = make_disk(scratch, 8 << 30)
        lower = container_disk("build-" + name)
        cfg = run_cfg(argv, mode="build", user=user, cwd=cwd, layer_dev="vdc",
                      layer_max=64 << 20, scratch_dev="vdd")
        vm = VM("build-" + name, cfg, [(lower, disk_fmt(), False), (layer, "raw", False),
                                       (scratch, sfmt, False)])
        code = exit_code(vm)
        vm.wait_type("done")
        vm.finish()
        expect(code == 0, "build %s: %r %r" % (name, code, vm.out), vm)
        with open(layer, "rb") as f:
            n = struct.unpack("<Q", f.read(8))[0]
            data = f.read(n)
        with tarfile.open(fileobj=io.BytesIO(data)) as t:
            members = {m.name: m for m in t.getmembers()}
        if name == "noop":
            expect(members == {}, "RUN true layer not empty: %r" % list(members))
        else:
            expect(vm.out["stdout"] == b"nobody 755\n/home/nobody/work\n", "workdir: %r" % vm.out, vm)
            w = members.get("home/nobody/work")
            expect(w is not None and w.uid == 65534 and "home/nobody/work/f" in members,
                   "workdir layer: %r" % {k: (m.uid, m.gid) for k, m in members.items()})


def test_tty_input():
    vm = run("ttyin", ["/bin/sh"], tty=True, stdin=True)
    vm.wait_type("started")
    time.sleep(0.5)
    vm.send(t="resize", rows=33, cols=99)
    vm.stdin(b"stty size; exit 5\n")
    code = exit_code(vm)
    vm.finish()
    expect(code == 5 and b"33 99" in vm.out["stdout"], "tty input: %r" % vm.out["stdout"], vm)


def tar_bytes(files):
    bio = io.BytesIO()
    with tarfile.open(fileobj=bio, mode="w", format=tarfile.PAX_FORMAT) as t:
        for name, data in files.items():
            if data is None:
                ti = tarfile.TarInfo(name)
                ti.type = tarfile.DIRTYPE
                ti.mode = 0o755
                t.addfile(ti)
            else:
                ti = tarfile.TarInfo(name)
                ti.size = len(data)
                ti.mode = 0o644
                t.addfile(ti, io.BytesIO(data))
    return bio.getvalue()


def test_volumes():
    vols = []
    for name, files in [("vol-a.raw", {"keep": b"k\n", "sub": None, "sub/f": b"f\n"}),
                        ("vol-b.raw", {"r": b"read only\n"})]:
        p = os.path.join(ARGS.work, name)
        with open(p, "wb") as f:
            f.write(tar_bytes(files))
        vols.append(p)
    vm = run("vol", ["/bin/sh", "-c",
                     "cat /ro/r; cat /work/keep /work/sub/f; "
                     "touch /ro/x 2>/dev/null && echo ro-writable; "
                     "rm /work/keep 2>/dev/null && echo work-writable; true"],
             extra_disks=[(vols[0], "raw", True), (vols[1], "raw", True)],
             volumes=[{"dev": "vdc", "target": "/work", "readonly": True},
                      {"dev": "vdd", "target": "/ro", "readonly": True}])
    code = exit_code(vm)
    vm.finish()
    expect(code == 0 and vm.out["stdout"] == b"read only\nk\nf\n",
           "volumes: %r %r" % (vm.out, code), vm)


def test_volumes_9p():
    """Live volumes: QEMU exports host folders over 9p; writes land on the
    host, ro stays ro, symlinks made in the guest resolve in the guest."""
    base = os.path.join(ARGS.work, "9p")
    shutil.rmtree(base, ignore_errors=True)
    rw, ro, outside = (os.path.join(base, n) for n in ("rw", "ro", "outside"))
    for d in (rw, ro, outside):
        os.makedirs(d)
    with open(os.path.join(rw, "in"), "w") as f:
        f.write("from host\n")
    with open(os.path.join(ro, "r"), "w") as f:
        f.write("ro\n")
    with open(os.path.join(outside, "secret"), "w") as f:
        f.write("secret\n")
    vm = run("vol9p", ["/bin/sh", "-c",
                       "cat /work/in /ro/r; echo out > /work/new; mkdir /work/d; "
                       "chmod 755 /work/new; touch /ro/x 2>/dev/null && echo ro-writable; "
                       "ln -s / /work/root; ln -s ../.. /work/up; "
                       "echo esc > /work/root/escaped; echo esc > /work/up/escaped2; "
                       "cat /work/up/outside/secret 2>/dev/null && echo escaped; "
                       "grep ' /work 9p ' /proc/mounts | grep -q rw, && "
                       "grep ' /ro 9p ' /proc/mounts | grep -q ro, && echo mounts-ok"],
             shares=[("kirevol0", rw, False), ("kirevol1", ro, True)],
             volumes=[{"kind": "9p", "tag": "kirevol0", "dev": "9p-volume-needs-vm-kit-3",
                       "target": "/work", "readonly": False},
                      {"kind": "9p", "tag": "kirevol1", "dev": "9p-volume-needs-vm-kit-3",
                       "target": "/ro", "readonly": True}])
    code = exit_code(vm)
    vm.finish()
    expect(code == 0 and vm.out["stdout"] == b"from host\nro\nmounts-ok\n",
           "volumes_9p: %r %r" % (vm.out, code), vm)
    with open(os.path.join(rw, "new")) as f:
        expect(f.read() == "out\n", "new file on the host", vm)
    st = os.stat(os.path.join(rw, "new"))
    expect(st.st_uid == os.getuid() and st.st_mode & 0o777 == 0o755,
           "owner/mode on the host: %d %o" % (st.st_uid, st.st_mode), vm)
    expect(os.path.isdir(os.path.join(rw, "d")), "mkdir on the host", vm)
    expect(sorted(os.listdir(ro)) == ["r"], "ro share written: %r" % os.listdir(ro), vm)
    expect(sorted(os.listdir(outside)) == ["secret"] and sorted(os.listdir(base)) == ["outside", "ro", "rw"],
           "write outside the share: %r %r" % (os.listdir(outside), os.listdir(base)), vm)
    # A kind this init doesn't know fails clearly instead of mounting something.
    vm = run("vol9p-kind", ["/bin/true"],
             volumes=[{"kind": "virtiofs", "tag": "x", "target": "/work", "readonly": False}])
    m = vm.wait_type("exit")
    vm.finish()
    expect(m["t"] == "error" and "not supported by this VM kit" in m.get("msg", ""),
           "unknown volume kind: %r" % m, vm)


def test_build():
    layer = os.path.join(ARGS.work, "layer.raw")
    scratch = os.path.join(ARGS.work, "scratch.disk")
    for p in (layer, scratch):
        if os.path.exists(p):
            os.unlink(p)
    with open(layer, "wb") as f:
        f.truncate(256 << 20)
    sfmt = make_disk(scratch, 8 << 30)
    lower = container_disk("build-lower")
    cfg = run_cfg(["/bin/sh", "-c",
                   "rm /etc/motd && mkdir -p /newdir && echo x > /newdir/f && "
                   "rm -rf /etc/apk && mkdir /etc/apk && echo y > /etc/apk/z && "
                   "cat /etc/resolv.conf >/dev/null && echo built"],
                  mode="build", layer_dev="vdc", layer_max=256 << 20, scratch_dev="vdd")
    vm = VM("build", cfg, [(lower, disk_fmt(), False), (layer, "raw", False), (scratch, sfmt, False)])
    code = exit_code(vm)
    vm.wait_type("done")
    vm.finish()
    expect(code == 0 and vm.out["stdout"] == b"built\n", "build: %r %r" % (code, vm.out), vm)
    with open(layer, "rb") as f:
        n = struct.unpack("<Q", f.read(8))[0]
        data = f.read(n)
    with tarfile.open(fileobj=io.BytesIO(data)) as t:
        names = t.getnames()
    log("   layer entries: %s" % names)
    for want in ["etc/.wh.motd", "newdir/f", "etc/apk/.wh..wh..opq", "etc/apk/z"]:
        expect(want in names, "%s missing from the layer: %r" % (want, names))
    for unwanted in ["etc/resolv.conf", "etc/hosts", "etc/hostname", "proc", "dev"]:
        expect(unwanted not in names, "%s should not be in the layer: %r" % (unwanted, names))
    # Apply the layer (gzipped, as the host will) onto a copy of the image
    # with incremental unpack, then check the result in a run.
    gz = os.path.join(ARGS.work, "layer.tar.gz")
    with open(gz, "wb") as f:
        f.write(gzip.compress(data))
    nxt = os.path.join(ARGS.work, "alpine-built.img")
    if os.path.exists(nxt):
        os.unlink(nxt)
    make_disk(nxt, 64 << 30, backing=image_disk())
    vm = VM("build-apply", {"mode": "unpack", "layers": [
        {"dev": "vdc", "media_type": "application/vnd.oci.image.layer.v1.tar+gzip"}]},
        [(nxt, disk_fmt(), False), (gz, "raw", True)], network=False)
    vm.wait_type("done")
    vm.finish()
    disk = os.path.join(ARGS.work, "built-run.disk")
    if os.path.exists(disk):
        os.unlink(disk)
    make_disk(disk, 4 << 30, backing=nxt)
    vm = VM("build-check", run_cfg(["/bin/sh", "-c", "ls /etc/motd 2>&1; ls /etc/apk; cat /newdir/f"]),
            [(disk, disk_fmt(), False)])
    exit_code(vm)
    vm.finish()
    out = vm.out["stdout"]
    expect(b"No such file" in out and b"z\nx\n" in out, "built image: %r" % out, vm)


def feature_layers():
    """Two hand-made layers covering what alpine does not: long names, pax
    xattrs, ownership, setuid, devices, fifos, hard links, whiteouts across
    layers, opaque dirs, an absolute symlink; layer 1 plain, layer 2 gzip."""
    def ti(name, type_=tarfile.REGTYPE, **kw):
        t = tarfile.TarInfo(name)
        t.type = type_
        t.mode = kw.pop("mode", 0o644)
        for k, v in kw.items():
            setattr(t, k, v)
        return t

    long = "feat/" + "L" * 150
    b1 = io.BytesIO()
    with tarfile.open(fileobj=b1, mode="w", format=tarfile.PAX_FORMAT) as t:
        t.addfile(ti("feat/", tarfile.DIRTYPE, mode=0o750, uid=1000, gid=2000))
        t.addfile(ti(long, size=4), io.BytesIO(b"long"))
        x = ti("feat/x", size=2, mode=0o4755)
        x.pax_headers = {"SCHILY.xattr.user.kire": "hello", "SCHILY.xattr.trusted.kire": "t"}
        t.addfile(x, io.BytesIO(b"x\n"))
        t.addfile(ti("feat/hard", tarfile.LNKTYPE, linkname="feat/x"))
        t.addfile(ti("feat/null", tarfile.CHRTYPE, mode=0o666, devmajor=1, devminor=3))
        t.addfile(ti("feat/blk", tarfile.BLKTYPE, mode=0o660, devmajor=7, devminor=0))
        t.addfile(ti("feat/fifo", tarfile.FIFOTYPE))
        t.addfile(ti("feat/abs", tarfile.SYMTYPE, linkname="/etc/os-release"))
        t.addfile(ti("opt/", tarfile.DIRTYPE, mode=0o755))
        t.addfile(ti("opt/a", size=0))
    b2 = io.BytesIO()
    with tarfile.open(fileobj=b2, mode="w", format=tarfile.GNU_FORMAT) as t:
        t.addfile(ti("feat/.wh.fifo", size=0))
        t.addfile(ti("opt/b", size=0))
        t.addfile(ti("opt/.wh..wh..opq", size=0))
    p1 = os.path.join(ARGS.work, "feat1.tar")
    p2 = os.path.join(ARGS.work, "feat2.tar.gz")
    with open(p1, "wb") as f:
        f.write(b1.getvalue())
    with open(p2, "wb") as f:
        f.write(gzip.compress(b2.getvalue()))
    return long, p1, p2


def test_unpack_features():
    long, p1, p2 = feature_layers()
    alpine, media = fetch_alpine().split("\n")
    img = os.path.join(ARGS.work, "feat.img")
    if os.path.exists(img):
        os.unlink(img)
    make_disk(img, 64 << 30)
    vm = VM("feat-unpack", {"mode": "unpack", "layers": [
        {"dev": "vdc", "media_type": media},
        {"dev": "vdd", "media_type": "application/vnd.oci.image.layer.v1.tar"},
        {"dev": "vde", "media_type": "application/vnd.oci.image.layer.v1.tar+gzip"}]},
        [(img, disk_fmt(), False), (alpine, "raw", True), (p1, "raw", True), (p2, "raw", True)],
        network=False)
    vm.wait_type("done")
    vm.finish()
    disk = os.path.join(ARGS.work, "feat-run.disk")
    if os.path.exists(disk):
        os.unlink(disk)
    make_disk(disk, 4 << 30, backing=img)
    vm = VM("feat-run", run_cfg(["/bin/sh", "-c",
        "cd /feat && stat -c '%n %u:%g %a %F %t,%T %h' . x hard null blk; "
        "ls fifo 2>&1; ls /opt; cat /" + long + "; readlink abs"]), [(disk, disk_fmt(), False)])
    exit_code(vm)
    vm.finish()
    out = vm.out["stdout"].decode()
    want = [". 1000:2000 750 directory 0,0 2",
            "x 0:0 4755 regular file 0,0 2",
            "hard 0:0 4755 regular file 0,0 2",
            "null 0:0 666 character special file 1,3 1",
            "blk 0:0 660 block special file 7,0 1",
            "No such file or directory", "b\nlong/etc/os-release"]
    for w in want:
        expect(w in out, "%r not in:\n%s" % (w, out), vm)
    if not have_qemu_img() and shutil.which("debugfs"):
        ea = subprocess.run(["debugfs", "-R", "ea_list /feat/x", img], capture_output=True, text=True).stdout
        expect("user.kire" in ea and "hello" in ea and "trusted.kire" in ea, "xattrs: %r" % ea)
    else:
        log("   (xattrs not checked: needs a raw image and debugfs)")


def test_persist():
    """Changes in a container disk survive a second boot of the same disk."""
    disk = container_disk("persist")
    vm = VM("persist1", run_cfg(["/bin/sh", "-c", "echo kept > /root/state"]), [(disk, disk_fmt(), False)])
    exit_code(vm)
    vm.finish()
    vm = VM("persist2", run_cfg(["cat", "/root/state"]), [(disk, disk_fmt(), False)])
    exit_code(vm)
    vm.finish()
    expect(vm.out["stdout"] == b"kept\n", "persist: %r" % vm.out["stdout"], vm)


def test_orphans():
    """A background child keeps stdout open: init must still finish."""
    vm = run("orphans", ["/bin/sh", "-c", "sleep 100 & echo started; exit 4"])
    code = exit_code(vm)
    vm.finish(30)
    expect(code == 4 and vm.out["stdout"] == b"started\n", "orphans: %r %r" % (code, vm.out), vm)


TESTS = ["unpack", "unpack_nomkfs", "unpack_features", "basic", "proc_init_hidden", "notfound", "tty", "tty_input", "user", "network", "network_none",
         "stdin", "stdin_bytes", "exec_and_signal", "build_noop_and_workdir", "volumes", "volumes_9p", "build", "persist", "orphans", "python_image", "debian_image",
         "debian_symlinks", "unpack_bad_gzip", "unpack_uuid"]


def main():
    global ARGS
    ap = argparse.ArgumentParser()
    ap.add_argument("--kit", required=True)
    ap.add_argument("--initramfs", required=True)
    ap.add_argument("--work", required=True)
    ap.add_argument("tests", nargs="*")
    ARGS = ap.parse_args()
    os.makedirs(ARGS.work, exist_ok=True)
    failed = []
    for name in ARGS.tests or TESTS:
        t = time.time()
        try:
            globals()["test_" + name]()
            log("PASS %s (%.1fs)" % (name, time.time() - t))
        except Exception as e:  # noqa: BLE001 - report and go on
            failed.append(name)
            log("FAIL %s: %s" % (name, e))
        finally:
            for q in VMS:
                if q.poll() is None:
                    q.kill()
                    q.wait()
            VMS.clear()
    log("%d failed: %s" % (len(failed), " ".join(failed)) if failed else "all passed")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
