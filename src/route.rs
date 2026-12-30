//! Targets and routes. A route is the chain of SSH hops from this machine to
//! a pane's host; the empty route is the local machine.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Route(pub Vec<String>);

fn valid_hop(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 255
        && !h.starts_with('-')
        && h.chars().all(|c| c.is_ascii_alphanumeric() || "._-@:[]%".contains(c))
        && h.chars().any(|c| c.is_ascii_alphanumeric())
        && split_hop(h).is_some()
}

/// A hop as ssh takes it: `user@host` or `host`, and the port if one was
/// given. `host:port`, `[address]` and `[address]:port` are understood; an
/// address with more than one colon and no brackets is an IPv6 address with
/// no port.
fn split_hop(h: &str) -> Option<(String, Option<u16>)> {
    let (user, rest) = match h.rsplit_once('@') {
        Some((u, r)) => (Some(u), r),
        None => (None, h),
    };
    let port = |p: &str| p.parse::<u16>().ok().filter(|p| *p != 0);
    let (host, port) = if let Some(inner) = rest.strip_prefix('[') {
        let (host, after) = inner.split_once(']')?;
        match after.strip_prefix(':') {
            Some(p) => (host, Some(port(p)?)),
            None if after.is_empty() => (host, None),
            None => return None,
        }
    } else {
        match rest.split_once(':') {
            Some((host, p)) if !p.contains(':') => (host, Some(port(p)?)),
            _ => (rest, None),
        }
    };
    let plain = |s: &str| !s.is_empty() && !s.starts_with('-') && !s.contains(['[', ']', '@']);
    if !plain(host) || user.is_some_and(|u| !plain(u) || u.contains(':')) {
        return None;
    }
    Some((user.map_or(host.to_string(), |u| format!("{u}@{host}")), port))
}

impl Route {
    pub fn local() -> Self {
        Route(vec![])
    }

    pub fn is_local(&self) -> bool {
        self.0.is_empty()
    }

    /// Hops that were stored, checked as `parse` checks them.
    pub fn from_hops(hops: Vec<String>) -> Option<Self> {
        (hops.len() <= 16 && hops.iter().all(|h| valid_hop(h))).then_some(Route(hops))
    }

    /// `local`, `host`, `user@host:port`, or `bastion>mid>host`.
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        if s.is_empty() || s == "local" {
            return Ok(Self::local());
        }
        let mut hops = Vec::new();
        for hop in s.split(['>', '›']) {
            let hop = hop.trim();
            if !valid_hop(hop) {
                fail!("route.invalid_host", hop = hop, target = s);
            }
            hops.push(hop.to_string());
        }
        if hops.len() > 16 {
            fail!("route.too_many_hops", target = s);
        }
        Ok(Route(hops))
    }

    /// This route as reached from a pane on `base`.
    pub fn relative_to(&self, base: &Route) -> Route {
        if self.is_local() {
            return base.clone();
        }
        let mut hops = base.0.clone();
        hops.extend(self.0.iter().cloned());
        Route(hops)
    }

    pub fn label(&self) -> String {
        if self.is_local() { "local".into() } else { self.0.join("›") }
    }

    fn id(&self) -> String {
        // The name decides which shared connection a route uses, so it
        // must not be possible to make a route whose name is another's:
        // 80 bits of SHA-256. Short, because a socket's path is.
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(self.0.join(">").as_bytes());
        hash[..10].iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn control_path(&self, runtime: &Path) -> String {
        runtime.join(format!("cm-{}", self.id())).to_string_lossy().into_owned()
    }

    /// The last hop as an ssh destination, and its port if it names one.
    /// The port goes in `-p`: ssh takes neither `host:port` nor, for an
    /// IPv6 address, the `ssh://` form.
    pub fn destination(&self) -> (String, Option<u16>) {
        let hop = self.0.last().expect("destination of the local route");
        split_hop(hop).expect("hops are checked when a route is made")
    }

    /// The route to the host this one is reached through.
    pub fn parent(&self) -> Route {
        Route(self.0[..self.0.len().saturating_sub(1)].to_vec())
    }

    /// Every route on the way, nearest first, ending with this one.
    pub fn prefixes(&self) -> Vec<Route> {
        (1..=self.0.len()).map(|n| Route(self.0[..n].to_vec())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        assert!(Route::parse("local").unwrap().is_local());
        assert!(Route::parse("").unwrap().is_local());
        assert_eq!(Route::parse("a").unwrap().0, ["a"]);
        assert_eq!(Route::parse(" bastion > me@mid:2222 >db ").unwrap().0, ["bastion", "me@mid:2222", "db"]);
        assert_eq!(Route::parse("a›b").unwrap().0, ["a", "b"]);
    }

    #[test]
    fn rejects_injection() {
        for bad in ["-oProxyCommand=x", "a>-b", "a b", "a;b", "a>>b", "$(x)", "a`b`", ">", "@", "a\nb"] {
            assert!(Route::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn relative() {
        let base = Route::parse("bastion").unwrap();
        assert_eq!(Route::parse("db").unwrap().relative_to(&base).label(), "bastion›db");
        assert_eq!(Route::parse("db").unwrap().relative_to(&Route::local()).label(), "db");
        assert_eq!(Route::local().relative_to(&base), base);
        assert_eq!(Route::parse("x>y").unwrap().relative_to(&Route::parse("a>b").unwrap()).0, ["a", "b", "x", "y"]);
    }

    #[test]
    fn paths_and_parents() {
        let rt = Path::new("/tmp/pm");
        let r = Route::parse("a>b:2200>me@c").unwrap();
        assert_eq!(r.destination(), ("me@c".to_string(), None));
        assert_eq!(r.parent().destination(), ("b".to_string(), Some(2200)));
        let dest = |s: &str| Route::parse(s).unwrap().destination();
        assert_eq!(dest("me@mid:2222"), ("me@mid".to_string(), Some(2222)));
        // IPv6: bare, with a zone, in brackets, with a port.
        assert_eq!(dest("::1"), ("::1".to_string(), None));
        assert_eq!(dest("u@fe80::1%en0"), ("u@fe80::1%en0".to_string(), None));
        assert_eq!(dest("[fe80::1%en0]"), ("fe80::1%en0".to_string(), None));
        assert_eq!(dest("u@[2001:db8::7]:2200"), ("u@2001:db8::7".to_string(), Some(2200)));
        for bad in ["h:0", "h:70000", "h:x", "h:", "[::1", "[::1]x", "[::1]:", "[]", "[-x]", "a@b@c", "u@", "@h", "[a]@h", "u:p@h"] {
            assert!(Route::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(r.prefixes().iter().map(Route::label).collect::<Vec<_>>(), ["a", "a›b:2200", "a›b:2200›me@c"]);
        assert_ne!(Route::parse("a>b").unwrap().control_path(rt), Route::parse("b").unwrap().control_path(rt));
        assert!(r.control_path(rt).len() < 90);
        assert_eq!(Route::parse("a").unwrap().control_path(rt), "/tmp/pm/cm-ca978112ca1bbdcafac2");
    }
}
