//! OCI user strings ("", "1000", "nginx", "nginx:www", "1000:1000")
//! resolved against the container's /etc/passwd and /etc/group.

#[derive(Debug, PartialEq)]
pub struct User {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub home: String,
}

struct Pw<'a> {
    name: &'a str,
    uid: u32,
    gid: u32,
    home: &'a str,
}

fn passwd_entries(text: &str) -> impl Iterator<Item = Pw<'_>> {
    text.lines().filter_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        if f.len() < 7 || l.starts_with('#') {
            return None;
        }
        Some(Pw {
            name: f[0],
            uid: f[2].parse().ok()?,
            gid: f[3].parse().ok()?,
            home: f[5],
        })
    })
}

fn group_entries(text: &str) -> impl Iterator<Item = (&str, u32, Vec<&str>)> {
    text.lines().filter_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        if f.len() < 4 || l.starts_with('#') {
            return None;
        }
        let members = f[3]
            .split(',')
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .collect();
        Some((f[0], f[2].parse().ok()?, members))
    })
}

pub fn resolve(spec: &str, passwd: &str, group: &str) -> Result<User, String> {
    let (u, g) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };
    let u = if u.is_empty() { "0" } else { u };
    let entry = match u.parse::<u32>() {
        Ok(uid) => passwd_entries(passwd).find(|p| p.uid == uid),
        Err(_) => Some(
            passwd_entries(passwd)
                .find(|p| p.name == u)
                .ok_or_else(|| {
                    format!(
                        "unable to find user {}: no matching entries in passwd file",
                        u
                    )
                })?,
        ),
    };
    let uid = entry
        .as_ref()
        .map(|p| p.uid)
        .unwrap_or_else(|| u.parse().unwrap());
    let mut gid = entry.as_ref().map(|p| p.gid).unwrap_or(0);
    let home = entry
        .as_ref()
        .map(|p| p.home.to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "/".to_string());
    if let Some(g) = g.filter(|g| !g.is_empty()) {
        gid = match g.parse::<u32>() {
            Ok(n) => n,
            Err(_) => group_entries(group)
                .find(|(n, _, _)| *n == g)
                .map(|(_, id, _)| id)
                .ok_or_else(|| {
                    format!(
                        "unable to find group {}: no matching entries in group file",
                        g
                    )
                })?,
        };
    }
    let mut groups = vec![gid];
    if let Some(p) = &entry {
        for (_, id, members) in group_entries(group) {
            if members.contains(&p.name) && !groups.contains(&id) {
                groups.push(id);
            }
        }
    }
    Ok(User {
        uid,
        gid,
        groups,
        home,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\n\
        nobody:x:65534:65534:nobody:/:/sbin/nologin\n\
        nginx:x:101:101:nginx:/var/lib/nginx:/sbin/nologin\n";
    const GROUP: &str = "root:x:0:root\nwww:x:33:nginx,other\nnginx:x:101:nginx\nwheel:x:10:root\n";

    fn r(s: &str) -> Result<User, String> {
        resolve(s, PASSWD, GROUP)
    }

    #[test]
    fn resolves_users() {
        assert_eq!(
            r("").unwrap(),
            User {
                uid: 0,
                gid: 0,
                groups: vec![0, 10],
                home: "/root".into()
            }
        );
        assert_eq!(
            r("nginx").unwrap(),
            User {
                uid: 101,
                gid: 101,
                groups: vec![101, 33],
                home: "/var/lib/nginx".into()
            }
        );
        assert_eq!(r("nginx:www").unwrap().gid, 33);
        assert_eq!(r("nobody").unwrap().uid, 65534);
        assert_eq!(
            r("1234:5").unwrap(),
            User {
                uid: 1234,
                gid: 5,
                groups: vec![5],
                home: "/".into()
            }
        );
        assert_eq!(r("65534").unwrap().gid, 65534);
        assert!(r("ghost").is_err());
        assert!(r("nginx:nogroup").is_err());
    }
}
