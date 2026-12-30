//! Targets and routes. A route is the chain of SSH hops from this machine to
//! a pane's host; the empty route is the local machine.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Route(pub Vec<String>);

fn valid_hop(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 255
        && !h.starts_with('-')
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-@:[]%".contains(c))
        && h.chars().any(|c| c.is_ascii_alphanumeric())
}

impl Route {
    pub fn local() -> Self {
        Route(vec![])
    }

    pub fn is_local(&self) -> bool {
        self.0.is_empty()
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
                bail!("invalid host {hop:?} in target {s:?}");
            }
            hops.push(hop.to_string());
        }
        if hops.len() > 16 {
            bail!("too many hops in {s:?}");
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
        if self.is_local() {
            "local".into()
        } else {
            self.0.join("›")
        }
    }

    fn id(&self) -> String {
        // FNV-1a: stable across builds, unlike std's hasher.
        let mut h: u64 = 0xcbf29ce484222325;
        for b in self.0.join(">").bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        format!("{h:016x}")
    }

    pub fn control_path(&self, runtime: &Path) -> String {
        runtime
            .join(format!("cm-{}", self.id()))
            .to_string_lossy()
            .into_owned()
    }

    /// The last hop as an ssh destination.
    pub fn destination(&self) -> String {
        let hop = self.0.last().expect("destination of the local route");
        // `ssh host:port` is not valid; the URI form is.
        if hop.contains(':') {
            format!("ssh://{hop}")
        } else {
            hop.to_string()
        }
    }

    /// The route to the host this one is reached through.
    pub fn parent(&self) -> Route {
        Route(self.0[..self.0.len().saturating_sub(1)].to_vec())
    }

    /// Every route on the way, nearest first, ending with this one.
    pub fn prefixes(&self) -> Vec<Route> {
        (1..=self.0.len())
            .map(|n| Route(self.0[..n].to_vec()))
            .collect()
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
        assert_eq!(
            Route::parse(" bastion > me@mid:2222 >db ").unwrap().0,
            ["bastion", "me@mid:2222", "db"]
        );
        assert_eq!(Route::parse("a›b").unwrap().0, ["a", "b"]);
    }

    #[test]
    fn rejects_injection() {
        for bad in [
            "-oProxyCommand=x",
            "a>-b",
            "a b",
            "a;b",
            "a>>b",
            "$(x)",
            "a`b`",
            ">",
            "@",
            "a\nb",
        ] {
            assert!(Route::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn relative() {
        let base = Route::parse("bastion").unwrap();
        assert_eq!(
            Route::parse("db").unwrap().relative_to(&base).label(),
            "bastion›db"
        );
        assert_eq!(
            Route::parse("db")
                .unwrap()
                .relative_to(&Route::local())
                .label(),
            "db"
        );
        assert_eq!(Route::local().relative_to(&base), base);
        assert_eq!(
            Route::parse("x>y")
                .unwrap()
                .relative_to(&Route::parse("a>b").unwrap())
                .0,
            ["a", "b", "x", "y"]
        );
    }

    #[test]
    fn paths_and_parents() {
        let rt = Path::new("/tmp/pm");
        let r = Route::parse("a>b:2200>me@c").unwrap();
        assert_eq!(r.destination(), "me@c");
        assert_eq!(r.parent().destination(), "ssh://b:2200");
        assert_eq!(
            r.prefixes().iter().map(Route::label).collect::<Vec<_>>(),
            ["a", "a›b:2200", "a›b:2200›me@c"]
        );
        assert_ne!(
            Route::parse("a>b").unwrap().control_path(rt),
            Route::parse("b").unwrap().control_path(rt)
        );
        assert!(r.control_path(rt).len() < 90);
    }
}
