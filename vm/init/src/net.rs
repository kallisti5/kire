//! lo and eth0 for QEMU's user-mode network (slirp), with plain ioctls.

use crate::sys::check;
use std::io;
use std::net::Ipv4Addr;

#[repr(C)]
struct IfReq {
    name: [u8; libc::IFNAMSIZ],
    // ifr_ifru: a sockaddr or flags; sockaddr is the largest member we use,
    // pad to the kernel's 24 bytes.
    data: [u8; 24],
}

/// struct rtentry (linux/route.h); libc only has it for musl.
#[repr(C)]
struct RtEntry {
    rt_pad1: libc::c_ulong,
    rt_dst: libc::sockaddr,
    rt_gateway: libc::sockaddr,
    rt_genmask: libc::sockaddr,
    rt_flags: libc::c_ushort,
    rt_pad2: libc::c_short,
    rt_pad3: libc::c_ulong,
    rt_pad4: *mut libc::c_void,
    rt_metric: libc::c_short,
    rt_dev: *mut libc::c_char,
    rt_mtu: libc::c_ulong,
    rt_window: libc::c_ulong,
    rt_irtt: libc::c_ushort,
}

fn sockaddr(ip: Ipv4Addr) -> libc::sockaddr {
    let sin = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(ip.octets()),
        },
        sin_zero: [0; 8],
    };
    unsafe { std::mem::transmute::<libc::sockaddr_in, libc::sockaddr>(sin) }
}

fn ifreq(name: &str) -> IfReq {
    let mut r = IfReq {
        name: [0; libc::IFNAMSIZ],
        data: [0; 24],
    };
    r.name[..name.len()].copy_from_slice(name.as_bytes());
    r
}

struct Sock(libc::c_int);
impl Drop for Sock {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

fn ioctl_addr(s: &Sock, req: libc::c_ulong, ifname: &str, ip: Ipv4Addr) -> io::Result<()> {
    let mut r = ifreq(ifname);
    let sa = sockaddr(ip);
    unsafe {
        std::ptr::copy_nonoverlapping(
            &sa as *const libc::sockaddr as *const u8,
            r.data.as_mut_ptr(),
            std::mem::size_of::<libc::sockaddr>(),
        )
    };
    check(unsafe { libc::ioctl(s.0, req as _, &mut r) }).map(drop)
}

fn up(s: &Sock, ifname: &str) -> io::Result<()> {
    let mut r = ifreq(ifname);
    check(unsafe { libc::ioctl(s.0, libc::SIOCGIFFLAGS as _, &mut r) })?;
    let mut flags = i16::from_ne_bytes([r.data[0], r.data[1]]);
    flags |= (libc::IFF_UP | libc::IFF_RUNNING) as i16;
    r.data[..2].copy_from_slice(&flags.to_ne_bytes());
    check(unsafe { libc::ioctl(s.0, libc::SIOCSIFFLAGS as _, &mut r) }).map(drop)
}

fn wrap(r: io::Result<()>, what: &str) -> io::Result<()> {
    r.map_err(|e| io::Error::new(e.kind(), format!("network: {}: {}", what, e)))
}

/// Bring up lo; with `eth0`, also 10.0.2.15/24 via 10.0.2.2.
pub fn setup(eth0: bool) -> io::Result<()> {
    let s = Sock(check(unsafe {
        libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0)
    })?);
    wrap(
        ioctl_addr(
            &s,
            libc::SIOCSIFADDR as _,
            "lo",
            Ipv4Addr::new(127, 0, 0, 1),
        ),
        "lo address",
    )?;
    wrap(up(&s, "lo"), "lo up")?;
    if !eth0 {
        return Ok(());
    }
    // The NIC may still be probing on a slow (TCG) boot.
    let mut tries = 0;
    while !std::path::Path::new("/sys/class/net/eth0").exists() && tries < 100 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        tries += 1;
    }
    wrap(
        ioctl_addr(
            &s,
            libc::SIOCSIFADDR as _,
            "eth0",
            Ipv4Addr::new(10, 0, 2, 15),
        ),
        "eth0 address",
    )?;
    wrap(
        ioctl_addr(
            &s,
            libc::SIOCSIFNETMASK as _,
            "eth0",
            Ipv4Addr::new(255, 255, 255, 0),
        ),
        "eth0 netmask",
    )?;
    wrap(up(&s, "eth0"), "eth0 up")?;
    let mut rt: RtEntry = unsafe { std::mem::zeroed() };
    rt.rt_dst = sockaddr(Ipv4Addr::UNSPECIFIED);
    rt.rt_genmask = sockaddr(Ipv4Addr::UNSPECIFIED);
    rt.rt_gateway = sockaddr(Ipv4Addr::new(10, 0, 2, 2));
    rt.rt_flags = (libc::RTF_UP | libc::RTF_GATEWAY) as libc::c_ushort;
    wrap(
        check(unsafe { libc::ioctl(s.0, libc::SIOCADDRT as _, &mut rt) }).map(drop),
        "default route",
    )
}
