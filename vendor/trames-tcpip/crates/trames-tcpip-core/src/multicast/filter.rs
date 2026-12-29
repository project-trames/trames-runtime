//! RFC 3376 / RFC 3810 per-interface aggregation, also used by RFC 9776/9777.
use crate::wire::{Error, Result, multicast::valid_source};
use alloc::collections::BTreeSet;
use core::net::IpAddr;

/// In INCLUDE mode, accept only the listed sources. In EXCLUDE mode,
/// accept every source except the listed ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Include,
    Exclude,
}

/// Treatment of any-source requests for addresses in the default SSM ranges.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SsmPolicy {
    /// Require explicit sources for 232/8 and ff3x::/32.
    #[default]
    RequireSources,
    /// Allow EXCLUDE too, matching Linux's general-purpose socket API.
    AllowAnySource,
}

/// One listener's interest, or the union of several listeners' interests.
/// The default (empty INCLUDE) means no interest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub mode: Mode,
    pub sources: BTreeSet<IpAddr>,
}
impl Filter {
    pub fn any() -> Self {
        Self {
            mode: Mode::Exclude,
            sources: BTreeSet::new(),
        }
    }
    pub fn include(sources: impl IntoIterator<Item = IpAddr>) -> Self {
        Self {
            mode: Mode::Include,
            sources: sources.into_iter().collect(),
        }
    }
    pub fn exclude(sources: impl IntoIterator<Item = IpAddr>) -> Self {
        Self {
            mode: Mode::Exclude,
            sources: sources.into_iter().collect(),
        }
    }
    pub fn inactive(&self) -> bool {
        self.mode == Mode::Include && self.sources.is_empty()
    }
    pub fn accepts(&self, source: IpAddr) -> bool {
        self.sources.contains(&source) == (self.mode == Mode::Include)
    }
    /// Validate one link's group and source address families. All-hosts
    /// subscriptions and node-local groups are allowed but never advertised.
    pub fn validate(&self, group: IpAddr) -> Result<()> {
        self.validate_with_policy(group, SsmPolicy::RequireSources)
    }
    /// Validate an aggregate using the same policy as its link.
    pub fn validate_with_policy(&self, group: IpAddr, policy: SsmPolicy) -> Result<()> {
        if !group.is_multicast()
            || policy == SsmPolicy::RequireSources
                && source_specific(group)
                && self.mode == Mode::Exclude
            || matches!(group,IpAddr::V6(a) if matches!(a.octets()[1]&15,0|15))
            || self
                .sources
                .iter()
                .any(|&s| s.is_ipv4() != group.is_ipv4() || !valid_source(s))
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
    /// Merge allowed traffic. Exclusions survive only if every listener
    /// would reject the source. The result is independent of input order.
    pub fn merge(&mut self, other: &Self) {
        use Mode::*;
        match (self.mode, other.mode) {
            (Include, Include) => self.sources.extend(other.sources.iter().copied()),
            (Exclude, Exclude) => self.sources.retain(|s| other.sources.contains(s)),
            (Exclude, Include) => self.sources.retain(|s| !other.sources.contains(s)),
            (Include, Exclude) => {
                self.sources = other.sources.difference(&self.sources).copied().collect();
                self.mode = Exclude;
            }
        }
    }
}
/// The default source-specific multicast ranges (232/8 and ff3x::/32).
pub fn source_specific(group: IpAddr) -> bool {
    match group {
        IpAddr::V4(a) => a.octets()[0] == 232,
        IpAddr::V6(a) => a.segments()[0] & 0xfff0 == 0xff30 && a.segments()[1] == 0,
    }
}
