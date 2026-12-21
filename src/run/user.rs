//! Which user and groups the container's process runs as.
//!
//! The block gives `user` as numbers, the image config as `user`,
//! `uid`, `name`, `uid:gid` or `name:group`. The OCI spec only knows numbers,
//! so names are looked up in the image's own `/etc/passwd` and `/etc/group`,
//! as Docker does. A user without a group takes the group of its passwd line
//! and the groups that list it as a member.

use std::fmt;

use crate::config::model::User;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedUser {
    pub uid: u32,
    pub gid: u32,
    pub additional_gids: Vec<u32>,
    /// The passwd line's home directory, for `HOME` when the image sets none.
    pub home: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UserError {
    UnknownUser(String),
    UnknownGroup(String),
    Malformed(String),
}

impl fmt::Display for UserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UserError::UnknownUser(name) => {
                write!(f, "user {name} is not in the image's /etc/passwd")
            }
            UserError::UnknownGroup(name) => {
                write!(f, "group {name} is not in the image's /etc/group")
            }
            UserError::Malformed(spec) => write!(f, "{spec:?} is not a user"),
        }
    }
}

impl std::error::Error for UserError {}

/// The user the container runs as: the block's `user` if it has one, else
/// the image config's `User`, else root.
pub fn user_spec(block: Option<User>, image: &str) -> String {
    match block {
        Some(User {
            uid,
            gid: Some(gid),
        }) => format!("{uid}:{gid}"),
        Some(User { uid, gid: None }) => uid.to_string(),
        None => image.to_string(),
    }
}

struct Passwd<'a> {
    name: &'a str,
    uid: u32,
    gid: u32,
    home: &'a str,
}

fn passwd_lines(passwd: &str) -> impl Iterator<Item = Passwd<'_>> {
    passwd.lines().filter_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _password = fields.next()?;
        let uid = fields.next()?.parse().ok()?;
        let gid = fields.next()?.parse().ok()?;
        let _gecos = fields.next()?;
        let home = fields.next()?;
        Some(Passwd {
            name,
            uid,
            gid,
            home,
        })
    })
}

/// `(name, gid, members)` of each line of `/etc/group`.
fn group_lines(group: &str) -> impl Iterator<Item = (&str, u32, Vec<&str>)> {
    group.lines().filter_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _password = fields.next()?;
        let gid = fields.next()?.parse().ok()?;
        let members = fields
            .next()
            .unwrap_or("")
            .split(',')
            .filter(|member| !member.is_empty())
            .collect();
        Some((name, gid, members))
    })
}

/// Resolves `spec` (`""`, `user`, `user:group`) against the image's passwd
/// and group files, either of which may be missing.
pub fn resolve_user(
    spec: &str,
    passwd: Option<&str>,
    group: Option<&str>,
) -> Result<ResolvedUser, UserError> {
    let spec = spec.trim();
    let (user_part, group_part) = match spec.split_once(':') {
        Some((user, group)) => (user, Some(group)),
        None => (spec, None),
    };
    if user_part.contains(':') || group_part.is_some_and(|g| g.is_empty() || g.contains(':')) {
        return Err(UserError::Malformed(spec.to_string()));
    }
    let user_part = if user_part.is_empty() { "0" } else { user_part };

    let entry = match user_part.parse::<u32>() {
        Ok(uid) => passwd_lines(passwd.unwrap_or("")).find(|entry| entry.uid == uid),
        Err(_) => Some(
            passwd_lines(passwd.unwrap_or(""))
                .find(|entry| entry.name == user_part)
                .ok_or_else(|| UserError::UnknownUser(user_part.to_string()))?,
        ),
    };
    let uid = match (&entry, user_part.parse::<u32>()) {
        (_, Ok(uid)) => uid,
        (Some(entry), Err(_)) => entry.uid,
        (None, Err(_)) => unreachable!("a name was found or refused above"),
    };

    let groups = group.unwrap_or("");
    let (gid, additional_gids) = match group_part {
        Some(wanted) => {
            let gid = match wanted.parse::<u32>() {
                Ok(gid) => gid,
                Err(_) => group_lines(groups)
                    .find(|(name, _, _)| *name == wanted)
                    .map(|(_, gid, _)| gid)
                    .ok_or_else(|| UserError::UnknownGroup(wanted.to_string()))?,
            };
            (gid, Vec::new())
        }
        None => {
            let gid = entry.as_ref().map_or(0, |entry| entry.gid);
            let mut additional: Vec<u32> = match &entry {
                Some(entry) => group_lines(groups)
                    .filter(|(_, _, members)| members.contains(&entry.name))
                    .map(|(_, gid, _)| gid)
                    .collect(),
                None => Vec::new(),
            };
            additional.retain(|extra| *extra != gid);
            additional.sort_unstable();
            additional.dedup();
            (gid, additional)
        }
    };

    Ok(ResolvedUser {
        uid,
        gid,
        additional_gids,
        home: entry.map(|entry| entry.home.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\n\
                          www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin\n\
                          app:x:1000:1000::/home/app:/bin/sh\n";
    const GROUP: &str =
        "root:x:0:\nwww-data:x:33:\nstaff:x:50:app,other\napp:x:1000:\nlogs:x:60:app\n";

    fn resolve(spec: &str) -> Result<ResolvedUser, UserError> {
        resolve_user(spec, Some(PASSWD), Some(GROUP))
    }

    #[test]
    fn the_block_wins_over_the_image() {
        let block = Some(User {
            uid: 7,
            gid: Some(8),
        });
        assert_eq!(user_spec(block, "nobody"), "7:8");
        assert_eq!(user_spec(Some(User { uid: 7, gid: None }), "nobody"), "7");
        assert_eq!(user_spec(None, "nobody"), "nobody");
    }

    #[test]
    fn empty_is_root() {
        let user = resolve("").unwrap();
        assert_eq!((user.uid, user.gid), (0, 0));
        assert_eq!(user.home.as_deref(), Some("/root"));
    }

    #[test]
    fn a_name_takes_its_passwd_group_and_its_member_groups() {
        let user = resolve("app").unwrap();
        assert_eq!((user.uid, user.gid), (1000, 1000));
        assert_eq!(user.additional_gids, vec![50, 60]);
        assert_eq!(user.home.as_deref(), Some("/home/app"));
    }

    #[test]
    fn a_number_that_passwd_knows_is_the_same_user() {
        assert_eq!(resolve("1000").unwrap(), resolve("app").unwrap());
    }

    #[test]
    fn a_number_that_passwd_does_not_know_runs_as_group_root() {
        let user = resolve("4242").unwrap();
        assert_eq!((user.uid, user.gid), (4242, 0));
        assert!(user.additional_gids.is_empty());
        assert_eq!(user.home, None);
    }

    #[test]
    fn an_explicit_group_is_the_only_group() {
        let user = resolve("app:staff").unwrap();
        assert_eq!((user.uid, user.gid), (1000, 50));
        assert!(user.additional_gids.is_empty());
        assert_eq!(resolve("33:99").unwrap().gid, 99);
        assert_eq!(resolve("4242:7").unwrap().uid, 4242);
    }

    #[test]
    fn a_name_the_image_does_not_have_is_refused() {
        assert_eq!(
            resolve("ghost").unwrap_err(),
            UserError::UnknownUser("ghost".to_string())
        );
        assert_eq!(
            resolve("app:ghosts").unwrap_err(),
            UserError::UnknownGroup("ghosts".to_string())
        );
        assert!(matches!(
            resolve_user("app", None, None),
            Err(UserError::UnknownUser(_))
        ));
    }

    #[test]
    fn numbers_need_no_files() {
        let user = resolve_user("1:2", None, None).unwrap();
        assert_eq!((user.uid, user.gid), (1, 2));
    }

    #[test]
    fn a_malformed_spec_is_refused() {
        for spec in ["a:b:c", "app:", ":"] {
            assert!(
                matches!(resolve(spec), Err(UserError::Malformed(_))),
                "{spec}"
            );
        }
    }
}
