//! `unpack` mode: layer blobs (vdc…) → ext4 on vda.

use crate::json::{obj, Value};
use crate::layer;
use crate::sys;
use crate::vm::{self, Fail, R};
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::process::{Command, Stdio};

const ROOT: &str = "/newroot";

pub fn unpack(cfg: &Value) -> R<()> {
    // A fresh disk gets a filesystem; a disk backed by a previous build
    // step already has one and just gets more layers.
    // "mkfs": true formats, false never does (vda must already hold the
    // previous build step's filesystem); absent: format only a blank disk.
    let has_fs = vm::has_ext4("/dev/vda")?;
    // "uuid": fixed filesystem UUID and hash seed (see vm::mke2fs).
    let uuid = cfg.get("uuid").and_then(Value::as_str);
    match cfg.get("mkfs").and_then(Value::as_bool) {
        Some(true) => vm::mke2fs("/dev/vda", uuid)?,
        Some(false) if !has_fs => {
            return Err(Fail::other(
                "mkfs is false but /dev/vda has no ext4 filesystem",
            ))
        }
        Some(false) => {}
        None if !has_fs => vm::mke2fs("/dev/vda", uuid)?,
        None => {}
    }
    fs::create_dir_all(ROOT)?;
    sys::mount("/dev/vda", Path::new(ROOT), "ext4", 0, "noinit_itable")?;
    let layers = cfg.get("layers").and_then(Value::as_arr).unwrap_or(&[]);
    for (i, l) in layers.iter().enumerate() {
        let dev = format!("/dev/{}", l.str_of("dev"));
        apply_blob(&dev, l.str_of("media_type"))
            .map_err(|e| Fail::other(format!("layer {} ({}): {}", i + 1, dev, e.msg)))?;
    }
    unsafe { libc::sync() };
    vm::unmount_under(ROOT);
    vm::send(&obj(&[("t", "done".into())]));
    Ok(())
}

fn apply_blob(dev: &str, media_type: &str) -> R<()> {
    let mut f = File::open(dev)?;
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic)?;
    drop(f);
    let f = File::open(dev)?;
    if magic == [0x28, 0xb5, 0x2f, 0xfd] || media_type.ends_with("+zstd") {
        return Err(Fail::other("zstd-compressed layers are not supported"));
    }
    if magic[..2] == [0x1f, 0x8b] {
        let mut child = Command::new("/bin/busybox")
            .args(["gzip", "-dc"])
            .stdin(Stdio::from(f))
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| Fail::other(format!("/bin/busybox gzip: {}", e)))?;
        let out = child.stdout.take().unwrap();
        let mut input = BufReader::with_capacity(1 << 20, out);
        let r = apply_chrooted(&mut input);
        // Let gzip finish (the tar's end may come before the gzip end).
        let _ = io::copy(&mut input, &mut io::sink());
        drop(input);
        let st = child.wait()?;
        // A CRC or length error only shows at the end of the stream, after
        // the tar itself may have ended cleanly. (busybox gzip ignores the
        // zero padding after the blob's last byte.)
        if !st.success() {
            return Err(Fail::other(format!(
                "gzip -dc failed ({}): corrupt layer",
                st
            )));
        }
        r.map(drop)
    } else {
        apply_chrooted(&mut BufReader::with_capacity(1 << 20, f)).map(drop)
    }
}

/// Apply inside a chroot so absolute symlinks in the layer resolve inside
/// the image, then come back out.
fn apply_chrooted(input: &mut dyn Read) -> R<layer::ApplyStats> {
    let old = File::open("/")?;
    let c = sys::cpath(Path::new(ROOT))?;
    sys::check(unsafe { libc::chroot(c.as_ptr()) })?;
    let _ = std::env::set_current_dir("/");
    let r = layer::apply(Path::new("/"), input, true);
    unsafe {
        libc::fchdir(old.as_raw_fd());
        libc::chroot(c".".as_ptr());
    }
    let _ = std::env::set_current_dir("/");
    let st = r?;
    eprintln!(
        "kire-init: layer applied: {} entries, {} whiteouts, {} warnings",
        st.entries, st.whiteouts, st.warnings
    );
    Ok(st)
}
