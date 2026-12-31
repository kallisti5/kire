//! tar reader and writer: ustar, pax (long names, xattrs, big numbers),
//! GNU long names, all the entry kinds a container layer needs.

use std::io::{self, Read, Write};

const BLOCK: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    HardLink,
    Symlink,
    Char,
    Block,
    Dir,
    Fifo,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Header {
    /// Path as stored (bytes, no NUL), e.g. `etc/motd` or `./etc/`.
    pub path: Vec<u8>,
    /// Symlink target or hard link target path.
    pub link: Vec<u8>,
    pub kind: Kind,
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    pub size: u64,
    pub mtime: i64,
    pub major: u32,
    pub minor: u32,
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Header {
    pub fn new(path: &[u8], kind: Kind) -> Header {
        Header {
            path: path.to_vec(),
            link: Vec::new(),
            kind,
            mode: if kind == Kind::Dir { 0o755 } else { 0o644 },
            uid: 0,
            gid: 0,
            size: 0,
            mtime: 0,
            major: 0,
            minor: 0,
            xattrs: Vec::new(),
        }
    }
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn cstr(field: &[u8]) -> &[u8] {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    &field[..end]
}

/// Octal (space/NUL padded) or GNU base-256 number field.
fn parse_num(field: &[u8]) -> io::Result<u64> {
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        if field[0] & 0x40 != 0 {
            return Err(bad("negative base-256 number in tar header"));
        }
        let mut n: u64 = (field[0] & 0x3f) as u64;
        for &b in &field[1..] {
            n = n
                .checked_mul(256)
                .ok_or_else(|| bad("tar number overflow"))?
                | b as u64;
        }
        return Ok(n);
    }
    let mut n: u64 = 0;
    let mut seen = false;
    for &b in field {
        match b {
            b'0'..=b'7' => {
                n = n.checked_mul(8).ok_or_else(|| bad("tar number overflow"))? + (b - b'0') as u64;
                seen = true;
            }
            b' ' if !seen => {}
            b' ' | 0 => break,
            _ => {
                return Err(bad(format!(
                    "bad octal field {:?}",
                    String::from_utf8_lossy(field)
                )))
            }
        }
    }
    Ok(n)
}

pub struct Reader<R: Read> {
    r: R,
    /// Data bytes (plus padding) of the current entry not yet consumed.
    remaining: u64,
    pad: u64,
    done: bool,
    /// The archive ended with a zero block (not just end of input).
    pub clean_end: bool,
}

impl<R: Read> Reader<R> {
    pub fn new(r: R) -> Reader<R> {
        Reader {
            r,
            remaining: 0,
            pad: 0,
            done: false,
            clean_end: false,
        }
    }

    fn read_block(&mut self, buf: &mut [u8; BLOCK]) -> io::Result<bool> {
        let mut got = 0;
        while got < BLOCK {
            match self.r.read(&mut buf[got..]) {
                Ok(0) if got == 0 => return Ok(false),
                Ok(0) => return Err(bad("tar stream truncated inside a header")),
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    fn read_data(&mut self, size: u64) -> io::Result<Vec<u8>> {
        if size > 64 << 20 {
            return Err(bad("tar metadata entry too large"));
        }
        self.remaining = size;
        self.pad = (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64;
        let mut v = Vec::with_capacity(size as usize);
        self.copy_data(&mut v)?;
        Ok(v)
    }

    /// Skip whatever is left of the current entry's data.
    pub fn skip_data(&mut self) -> io::Result<()> {
        self.copy_data(&mut io::sink())
    }

    /// Copy the current entry's data to `w` (then it is consumed).
    pub fn copy_data(&mut self, w: &mut dyn Write) -> io::Result<()> {
        let mut buf = vec![0u8; 64 * 1024];
        while self.remaining > 0 {
            let want = buf.len().min(self.remaining as usize);
            let n = self.r.read(&mut buf[..want])?;
            if n == 0 {
                return Err(bad("tar stream truncated inside file data"));
            }
            w.write_all(&buf[..n])?;
            self.remaining -= n as u64;
        }
        while self.pad > 0 {
            let want = self.pad as usize;
            let n = self.r.read(&mut buf[..want])?;
            if n == 0 {
                // Some writers stop right after the last entry's data.
                self.pad = 0;
                break;
            }
            self.pad -= n as u64;
        }
        Ok(())
    }

    /// The next entry's header; its data must then be read with
    /// `copy_data` or `skip_data` (unread data is skipped automatically).
    pub fn next_header(&mut self) -> io::Result<Option<Header>> {
        self.skip_data()?;
        if self.done {
            return Ok(None);
        }
        let mut long_name: Option<Vec<u8>> = None;
        let mut long_link: Option<Vec<u8>> = None;
        let mut pax: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut block = [0u8; BLOCK];
        loop {
            if !self.read_block(&mut block)? {
                self.done = true;
                return Ok(None);
            }
            if block.iter().all(|&b| b == 0) {
                // End of archive (one or two zero blocks); trailing data
                // (zero padding of a disk) is ignored.
                self.done = true;
                self.clean_end = true;
                return Ok(None);
            }
            let stored = parse_num(&block[148..156])?;
            let sum: u64 = block
                .iter()
                .enumerate()
                .map(|(i, &b)| {
                    if (148..156).contains(&i) {
                        b' ' as u64
                    } else {
                        b as u64
                    }
                })
                .sum();
            let ssum: i64 = block
                .iter()
                .enumerate()
                .map(|(i, &b)| {
                    if (148..156).contains(&i) {
                        b' ' as i64
                    } else {
                        b as i8 as i64
                    }
                })
                .sum();
            if stored != sum && stored as i64 != ssum {
                return Err(bad("tar header checksum mismatch (not a tar stream?)"));
            }
            let size = parse_num(&block[124..136])?;
            let typeflag = block[156];
            match typeflag {
                b'x' => {
                    let data = self.read_data(size)?;
                    parse_pax(&data, &mut pax)?;
                    continue;
                }
                b'g' => {
                    // Global pax header: nothing in it matters for layers.
                    self.read_data(size)?;
                    continue;
                }
                b'L' => {
                    long_name = Some(cstr(&self.read_data(size)?).to_vec());
                    continue;
                }
                b'K' => {
                    long_link = Some(cstr(&self.read_data(size)?).to_vec());
                    continue;
                }
                _ => {}
            }
            let kind = match typeflag {
                b'0' | 0 | b'7' => Kind::File,
                b'1' => Kind::HardLink,
                b'2' => Kind::Symlink,
                b'3' => Kind::Char,
                b'4' => Kind::Block,
                b'5' => Kind::Dir,
                b'6' => Kind::Fifo,
                t => {
                    return Err(bad(format!(
                        "unsupported tar entry type {:?} for {}",
                        t as char,
                        String::from_utf8_lossy(cstr(&block[0..100]))
                    )))
                }
            };
            let posix = &block[257..263] == b"ustar\0";
            let mut path = cstr(&block[0..100]).to_vec();
            if posix && block[345] != 0 {
                let mut p = cstr(&block[345..500]).to_vec();
                p.push(b'/');
                p.extend_from_slice(&path);
                path = p;
            }
            let mut h = Header {
                path: long_name.take().unwrap_or(path),
                link: long_link
                    .take()
                    .unwrap_or_else(|| cstr(&block[157..257]).to_vec()),
                kind,
                mode: (parse_num(&block[100..108])? & 0o7777) as u32,
                uid: parse_num(&block[108..116])?,
                gid: parse_num(&block[116..124])?,
                size,
                mtime: parse_num(&block[136..148])? as i64,
                major: parse_num(&block[329..337]).unwrap_or(0) as u32,
                minor: parse_num(&block[337..345]).unwrap_or(0) as u32,
                xattrs: Vec::new(),
            };
            for (k, v) in pax.drain(..) {
                let num = || -> io::Result<u64> {
                    std::str::from_utf8(&v)
                        .ok()
                        .and_then(|s| s.split('.').next()?.parse().ok())
                        .ok_or_else(|| bad("bad pax number"))
                };
                match &k[..] {
                    b"path" => h.path = v,
                    b"linkpath" => h.link = v,
                    b"size" => h.size = num()?,
                    b"uid" => h.uid = num()?,
                    b"gid" => h.gid = num()?,
                    b"mtime" => h.mtime = num().unwrap_or(0) as i64,
                    b"SCHILY.devmajor" => h.major = num()? as u32,
                    b"SCHILY.devminor" => h.minor = num()? as u32,
                    _ if k.starts_with(b"SCHILY.xattr.") => {
                        h.xattrs.push((k[13..].to_vec(), v));
                    }
                    _ => {}
                }
            }
            // Only regular files carry data; the size of other kinds is
            // ignored (as Go's archive/tar, which wrote most layers, does).
            if h.kind != Kind::File {
                h.size = 0;
            }
            self.remaining = h.size;
            self.pad = (BLOCK as u64 - h.size % BLOCK as u64) % BLOCK as u64;
            return Ok(Some(h));
        }
    }
}

/// pax records: "<len> <key>=<value>\n".
fn parse_pax(mut data: &[u8], out: &mut Vec<(Vec<u8>, Vec<u8>)>) -> io::Result<()> {
    while !data.is_empty() {
        if data.iter().all(|&b| b == 0) {
            break;
        }
        let sp = data
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| bad("bad pax record"))?;
        let len: usize = std::str::from_utf8(&data[..sp])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| bad("bad pax record length"))?;
        if len <= sp + 1 || len > data.len() || data[len - 1] != b'\n' {
            return Err(bad("bad pax record"));
        }
        let rec = &data[sp + 1..len - 1];
        let eq = rec
            .iter()
            .position(|&b| b == b'=')
            .ok_or_else(|| bad("bad pax record"))?;
        out.push((rec[..eq].to_vec(), rec[eq + 1..].to_vec()));
        data = &data[len..];
    }
    Ok(())
}

fn put_octal(field: &mut [u8], n: u64) -> bool {
    let s = format!("{:0width$o}", n, width = field.len() - 1);
    if s.len() > field.len() - 1 {
        return false;
    }
    field[..s.len()].copy_from_slice(s.as_bytes());
    field[s.len()] = 0;
    true
}

fn pax_record(out: &mut Vec<u8>, key: &[u8], value: &[u8]) {
    let body = key.len() + value.len() + 3; // ' ', '=', '\n'
    let mut len = body + 1;
    while len != body + len.to_string().len() {
        len = body + len.to_string().len();
    }
    out.extend_from_slice(len.to_string().as_bytes());
    out.push(b' ');
    out.extend_from_slice(key);
    out.push(b'=');
    out.extend_from_slice(value);
    out.push(b'\n');
}

pub struct Writer<W: Write> {
    w: W,
    pub written: u64,
}

impl<W: Write> Writer<W> {
    pub fn new(w: W) -> Writer<W> {
        Writer { w, written: 0 }
    }

    fn put(&mut self, data: &[u8]) -> io::Result<()> {
        self.w.write_all(data)?;
        self.written += data.len() as u64;
        Ok(())
    }

    fn pad(&mut self, len: u64) -> io::Result<()> {
        let p = (BLOCK as u64 - len % BLOCK as u64) % BLOCK as u64;
        self.put(&[0u8; BLOCK][..p as usize])
    }

    fn raw_header(
        &mut self,
        h: &Header,
        name: &[u8],
        link: &[u8],
        typeflag: u8,
        size: u64,
    ) -> io::Result<()> {
        let mut b = [0u8; BLOCK];
        b[..name.len().min(100)].copy_from_slice(&name[..name.len().min(100)]);
        put_octal(&mut b[100..108], (h.mode & 0o7777) as u64);
        put_octal(&mut b[108..116], h.uid.min(0o7777777));
        put_octal(&mut b[116..124], h.gid.min(0o7777777));
        put_octal(&mut b[124..136], size.min(0o77777777777));
        put_octal(&mut b[136..148], h.mtime.clamp(0, 0o77777777777) as u64);
        b[156] = typeflag;
        b[157..157 + link.len().min(100)].copy_from_slice(&link[..link.len().min(100)]);
        b[257..263].copy_from_slice(b"ustar\0");
        b[263..265].copy_from_slice(b"00");
        put_octal(&mut b[329..337], (h.major as u64).min(0o7777777));
        put_octal(&mut b[337..345], (h.minor as u64).min(0o7777777));
        b[148..156].fill(b' ');
        let sum: u32 = b.iter().map(|&x| x as u32).sum();
        put_octal(&mut b[148..155], sum as u64);
        b[155] = b' ';
        self.put(&b)
    }

    /// Append an entry; for regular files, `data` must yield exactly
    /// `h.size` bytes.
    pub fn append(&mut self, h: &Header, data: Option<&mut dyn Read>) -> io::Result<()> {
        let mut pax = Vec::new();
        if h.path.len() > 100 {
            pax_record(&mut pax, b"path", &h.path);
        }
        if h.link.len() > 100 {
            pax_record(&mut pax, b"linkpath", &h.link);
        }
        if h.size > 0o77777777777 {
            pax_record(&mut pax, b"size", h.size.to_string().as_bytes());
        }
        if h.uid > 0o7777777 {
            pax_record(&mut pax, b"uid", h.uid.to_string().as_bytes());
        }
        if h.gid > 0o7777777 {
            pax_record(&mut pax, b"gid", h.gid.to_string().as_bytes());
        }
        if h.major > 0o7777777 || h.minor > 0o7777777 {
            pax_record(&mut pax, b"SCHILY.devmajor", h.major.to_string().as_bytes());
            pax_record(&mut pax, b"SCHILY.devminor", h.minor.to_string().as_bytes());
        }
        for (k, v) in &h.xattrs {
            let mut key = b"SCHILY.xattr.".to_vec();
            key.extend_from_slice(k);
            pax_record(&mut pax, &key, v);
        }
        if !pax.is_empty() {
            let mut name = b"PaxHeaders/".to_vec();
            let base = h
                .path
                .rsplit(|&c| c == b'/')
                .find(|s| !s.is_empty())
                .unwrap_or(b"x");
            name.extend_from_slice(&base[..base.len().min(80)]);
            let ph = Header::new(&name, Kind::File);
            self.raw_header(&ph, &name, b"", b'x', pax.len() as u64)?;
            self.put(&pax)?;
            self.pad(pax.len() as u64)?;
        }
        let typeflag = match h.kind {
            Kind::File => b'0',
            Kind::HardLink => b'1',
            Kind::Symlink => b'2',
            Kind::Char => b'3',
            Kind::Block => b'4',
            Kind::Dir => b'5',
            Kind::Fifo => b'6',
        };
        let size = if h.kind == Kind::File { h.size } else { 0 };
        self.raw_header(h, &h.path, &h.link, typeflag, size)?;
        if size > 0 {
            let r = data.ok_or_else(|| bad("file entry without data"))?;
            let mut buf = vec![0u8; 64 * 1024];
            let mut left = size;
            while left > 0 {
                let want = buf.len().min(left as usize);
                let n = r.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(bad(format!(
                        "{} shrank while being archived",
                        String::from_utf8_lossy(&h.path)
                    )));
                }
                self.put(&buf[..n])?;
                left -= n as u64;
            }
            self.pad(size)?;
        }
        Ok(())
    }

    /// Two zero blocks, flush, and give the writer back.
    pub fn finish(mut self) -> io::Result<W> {
        self.put(&[0u8; BLOCK * 2])?;
        self.w.flush()?;
        Ok(self.w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(data: &[u8]) -> Vec<(Header, Vec<u8>)> {
        let mut r = Reader::new(data);
        let mut out = Vec::new();
        while let Some(h) = r.next_header().unwrap() {
            let mut d = Vec::new();
            r.copy_data(&mut d).unwrap();
            out.push((h, d));
        }
        out
    }

    #[test]
    fn write_then_read_everything() {
        let long = vec![b'a'; 150];
        let mut long_path = b"dir/".to_vec();
        long_path.extend_from_slice(&long);
        let mut w = Writer::new(Vec::new());
        let mut d = Header::new(b"dir/", Kind::Dir);
        d.mode = 0o1777;
        d.mtime = 1700000000;
        w.append(&d, None).unwrap();
        let mut f = Header::new(&long_path, Kind::File);
        f.size = 5;
        f.uid = 3000000; // > 7 octal digits: needs pax
        f.gid = 42;
        f.xattrs
            .push((b"security.capability".to_vec(), vec![1, 0, 0, 2, 0xff]));
        f.xattrs.push((b"user.x".to_vec(), b"y".to_vec()));
        w.append(&f, Some(&mut &b"hello"[..])).unwrap();
        let mut l = Header::new(b"dir/link", Kind::Symlink);
        l.link = long.clone();
        w.append(&l, None).unwrap();
        let mut hl = Header::new(b"dir/hard", Kind::HardLink);
        hl.link = long_path.clone();
        w.append(&hl, None).unwrap();
        let mut c = Header::new(b"dev/null", Kind::Char);
        c.major = 1;
        c.minor = 3;
        w.append(&c, None).unwrap();
        w.append(&Header::new(b"fifo", Kind::Fifo), None).unwrap();
        let mut data = w.finish().unwrap();
        assert_eq!(data.len() % 512, 0);
        data.extend_from_slice(&[0u8; 4096]); // disk padding

        let e = entries(&data);
        assert_eq!(e.len(), 6);
        assert_eq!(e[0].0, d);
        assert_eq!(e[1].0, f);
        assert_eq!(e[1].1, b"hello");
        assert_eq!(e[2].0, l);
        assert_eq!(e[3].0, hl);
        assert_eq!(e[4].0, c);
        assert_eq!(e[5].0.kind, Kind::Fifo);
    }

    #[test]
    fn reads_gnu_long_names_and_ustar_prefix() {
        // GNU 'L' record followed by the real entry.
        let mut w = Writer::new(Vec::new());
        let name = vec![b'n'; 120];
        let mut l = Header::new(b"././@LongLink", Kind::File);
        l.size = name.len() as u64 + 1;
        let mut gnu = Vec::new();
        // Hand-build: write a file header then patch its typeflag to 'L'.
        let mut body = name.clone();
        body.push(0);
        w.append(&l, Some(&mut &body[..])).unwrap();
        let mut f = Header::new(b"short", Kind::File);
        f.size = 2;
        w.append(&f, Some(&mut &b"ok"[..])).unwrap();
        gnu.extend_from_slice(&w.finish().unwrap());
        gnu[156] = b'L';
        // fix checksum of the patched header
        gnu[148..156].fill(b' ');
        let sum: u32 = gnu[..512].iter().map(|&x| x as u32).sum();
        let s = format!("{:06o}\0 ", sum);
        gnu[148..156].copy_from_slice(s.as_bytes());
        let e = entries(&gnu);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].0.path, name);
        assert_eq!(e[0].1, b"ok");

        // ustar prefix field
        let mut w = Writer::new(Vec::new());
        w.append(&Header::new(b"base", Kind::Dir), None).unwrap();
        let mut t = w.finish().unwrap();
        t[345..348].copy_from_slice(b"pre");
        t[148..156].fill(b' ');
        let sum: u32 = t[..512].iter().map(|&x| x as u32).sum();
        t[148..156].copy_from_slice(format!("{:06o}\0 ", sum).as_bytes());
        assert_eq!(entries(&t)[0].0.path, b"pre/base");
    }

    #[test]
    fn rejects_bad_checksum_and_truncation() {
        let mut w = Writer::new(Vec::new());
        let mut f = Header::new(b"f", Kind::File);
        f.size = 1000;
        w.append(&f, Some(&mut &[7u8; 1000][..])).unwrap();
        let t = w.finish().unwrap();
        let mut bad = t.clone();
        bad[0] = b'g';
        assert!(Reader::new(&bad[..]).next_header().is_err());
        let mut r = Reader::new(&t[..700]);
        r.next_header().unwrap().unwrap();
        assert!(r.copy_data(&mut Vec::new()).is_err());
    }

    #[test]
    fn base256_numbers() {
        let mut f = [0u8; 12];
        f[0] = 0x80;
        f[11] = 1;
        f[10] = 2;
        assert_eq!(parse_num(&f).unwrap(), 0x201);
        assert_eq!(parse_num(b"0000644 \0").unwrap(), 0o644);
        assert_eq!(parse_num(b"   12\0").unwrap(), 0o12);
    }
}
