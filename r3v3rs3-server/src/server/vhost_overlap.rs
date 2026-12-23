//! Decides whether two virtual hosts of proxies on a shared port can match one common request
//! host. A restricted account must not take over the hosts of a proxy it does not see, so the
//! check must be conservative: a pair it cannot prove disjoint counts as overlapping.
//!
//! Two subject names use a cheap exact comparison. Any pair that holds a regex runs a product
//! search over the lazy DFAs of both patterns: it looks for a host that both patterns accept,
//! walking only the ASCII bytes a `Host` header can carry (`r3v3rs3_proxy` reads it with
//! `HeaderValue::to_str`). A host with a byte outside that alphabet never reaches the router, so
//! restricting the search to it stays sound.

use r3v3rs3_api::subject_name::SubjectName;
use r3v3rs3_api::vhost::VirtualHost;
use regex_automata::hybrid::LazyStateID;
use regex_automata::hybrid::dfa::DFA;
use regex_automata::nfa::thompson;
use regex_automata::util::syntax;
use regex_automata::{Anchored, util::start};
use std::collections::HashSet;

/// The work budget for one proxy validation: the sum of the NFA states of every pattern built
/// and the product states visited. The check runs inside the server loop, so without a bound a
/// restricted account could stall it with many expensive regexes.
pub const OVERLAP_BUDGET: usize = 50_000;

/// Whether two virtual hosts can match one common host. `budget` is the remaining work of the
/// whole validation; a regex pair that fails to build or exhausts the budget returns `true`, so
/// the caller refuses a host it cannot prove disjoint.
pub fn vhosts_overlap(a: &VirtualHost, b: &VirtualHost, budget: &mut usize) -> bool {
    match (a, b) {
        (VirtualHost::SubjectName(s1), VirtualHost::SubjectName(s2)) => {
            subject_names_overlap(s1, s2)
        }
        _ => regexes_intersect(&a.pattern(), &b.pattern(), budget),
    }
}

/// Two subject names overlap when they are the same name, the same address, or a wildcard that
/// covers the other name.
fn subject_names_overlap(a: &SubjectName, b: &SubjectName) -> bool {
    match (a, b) {
        (SubjectName::DnsName(n1), SubjectName::DnsName(n2)) => n1.eq_ignore_ascii_case(n2),
        (SubjectName::IPAddress(ip1), SubjectName::IPAddress(ip2)) => ip1 == ip2,
        (SubjectName::WildcardDnsName(w1), SubjectName::WildcardDnsName(w2)) => {
            w1.eq_ignore_ascii_case(w2)
        }
        (SubjectName::WildcardDnsName(_), SubjectName::DnsName(d)) => a.test(d),
        (SubjectName::DnsName(d), SubjectName::WildcardDnsName(_)) => b.test(d),
        _ => false,
    }
}

/// Whether two regex patterns can accept one common ASCII host. Builds each pattern once,
/// charges the budget for its NFA states, then runs the product search. A build error or an
/// exhausted budget counts as an overlap.
fn regexes_intersect(a: &str, b: &str, budget: &mut usize) -> bool {
    let (Some(a), Some(b)) = (build(a), build(b)) else {
        return true;
    };
    let cost = states(&a) + states(&b);
    *budget = match budget.checked_sub(cost) {
        Some(left) => left,
        None => return true,
    };
    search(&a, &b, budget).unwrap_or(true)
}

/// Builds the lazy DFA of a host pattern, ASCII first (a small DFA for `\w`-style classes) and
/// Unicode as a fallback for a pattern the ASCII syntax rejects (for example `\p{L}`). The ASCII
/// alphabet of the search makes both builds answer the same way on a real host.
fn build(pattern: &str) -> Option<DFA> {
    build_with(pattern, false).or_else(|| build_with(pattern, true))
}

fn build_with(pattern: &str, unicode: bool) -> Option<DFA> {
    let config = DFA::config()
        .unicode_word_boundary(true)
        .minimum_cache_clear_count(Some(0));
    DFA::builder()
        .configure(config)
        .syntax(syntax::Config::new().unicode(unicode).utf8(unicode))
        .thompson(thompson::Config::new().utf8(unicode))
        .build(pattern)
        .ok()
}

fn states(dfa: &DFA) -> usize {
    dfa.get_nfa().states().len()
}

/// `None` stands for a state that already matched, so every byte keeps the match.
type State = Option<LazyStateID>;

/// One side of the product search: its DFA and the lazy cache of that side.
struct Walker<'a> {
    dfa: &'a DFA,
    cache: regex_automata::hybrid::dfa::Cache,
}

impl<'a> Walker<'a> {
    fn new(dfa: &'a DFA) -> Self {
        Self {
            cache: dfa.create_cache(),
            dfa,
        }
    }

    /// The unanchored start state, or `None` on a cache error.
    fn start(&mut self) -> Option<State> {
        let config = start::Config::new().anchored(Anchored::No);
        let id = self.dfa.start_state(&mut self.cache, &config).ok()?;
        Some(Some(id))
    }

    /// The state after reading `byte`. A matched state stays matched; `None` on a cache error.
    fn step(&mut self, state: State, byte: u8) -> Option<State> {
        let Some(id) = state else { return Some(None) };
        let id = self.dfa.next_state(&mut self.cache, id, byte).ok()?;
        Some((!id.is_match()).then_some(id))
    }

    /// Whether the pattern matches the host that ends in this state; `None` on a cache error.
    fn accepts(&mut self, state: State) -> Option<bool> {
        let Some(id) = state else { return Some(true) };
        let id = self.dfa.next_eoi_state(&mut self.cache, id).ok()?;
        Some(id.is_match())
    }
}

fn dead(state: State) -> bool {
    state.is_some_and(|id| id.is_dead())
}

/// The ASCII bytes a `Host` header can carry: the visible range plus space and tab, which
/// `HeaderValue::to_str` allows.
fn alphabet() -> impl Iterator<Item = u8> {
    (0x20..0x7f).chain(*b"\t")
}

/// Searches the product of both DFAs for a host both patterns accept. `Some(true)` on a common
/// host, `Some(false)` when none exists, `None` when the budget runs out or a cache error stops
/// the walk.
fn search(a: &DFA, b: &DFA, budget: &mut usize) -> Option<bool> {
    let (mut a, mut b) = (Walker::new(a), Walker::new(b));
    let first = (a.start()?, b.start()?);
    let mut seen = HashSet::new();
    seen.insert(first);
    let mut open = vec![first];
    while let Some((x, y)) = open.pop() {
        *budget = budget.checked_sub(1)?;
        if both_accept(&mut a, &mut b, x, y)? {
            return Some(true);
        }
        push_successors(&mut a, &mut b, (x, y), &mut seen, &mut open)?;
    }
    Some(false)
}

fn both_accept(a: &mut Walker, b: &mut Walker, x: State, y: State) -> Option<bool> {
    Some(a.accepts(x)? && b.accepts(y)?)
}

/// Steps both sides on every byte of the alphabet and queues each new reachable product state
/// whose two sides are both alive.
fn push_successors(
    a: &mut Walker,
    b: &mut Walker,
    from: (State, State),
    seen: &mut HashSet<(State, State)>,
    open: &mut Vec<(State, State)>,
) -> Option<()> {
    for byte in alphabet() {
        let next = (a.step(from.0, byte)?, b.step(from.1, byte)?);
        if !dead(next.0) && !dead(next.1) && seen.insert(next) {
            open.push(next);
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn vhost(s: &str) -> VirtualHost {
        VirtualHost::from_str(s).unwrap()
    }

    fn overlaps(a: &str, b: &str) -> bool {
        let mut budget = OVERLAP_BUDGET;
        vhosts_overlap(&vhost(a), &vhost(b), &mut budget)
    }

    /// Every intersecting pair is reported as overlapping, and `VirtualHost::test` confirms the
    /// named common host matches both patterns. The source is BUG-464 and the router's matcher.
    #[test]
    fn intersecting_patterns_overlap_and_share_the_named_host() {
        let cases = [
            (
                r"^admin\.example\.com$",
                "*.example.com",
                "admin.example.com",
            ),
            (
                r"^(staging-)?admin\.example\.com$",
                r"^admin\.example\.com$",
                "admin.example.com",
            ),
            (
                r"^app-[0-9]+\.example\.com$",
                r"^app-7\.example\.(com|net)$",
                "app-7.example.com",
            ),
            (
                r"^\w{1,10}\.example\.com$",
                "*.example.com",
                "web.example.com",
            ),
            (r"\badmin\b", r"^admin\.example\.com$", "admin.example.com"),
            (
                r"^\p{L}+\.example\.com$",
                "*.example.com",
                "shop.example.com",
            ),
            (r"^([a-z]+\.)+my\.vow$", r"^[a-z.]+\.vow$", "a.my.vow"),
        ];
        for (a, b, host) in cases {
            assert!(overlaps(a, b), "{a} and {b} must overlap");
            assert!(overlaps(b, a), "{b} and {a} must overlap (order)");
            assert!(vhost(a).test(host), "{a} must match {host}");
            assert!(vhost(b).test(host), "{b} must match {host}");
        }
    }

    /// Patterns that share no host are reported as disjoint. The named host is one each pattern
    /// rejects, so a fix that answers "overlap" for every regex fails this test.
    #[test]
    fn disjoint_patterns_do_not_overlap() {
        let cases = [
            (r"^admin\.example\.org$", "*.example.com"),
            (r"^a\.b\.example\.com$", "*.example.com"),
            (r"^app-[0-9]+\.example\.com$", r"^web-[0-9]+\.example\.com$"),
            (r"^\w{1,63}\.example\.org$", r"^[\w-]{1,63}\.example\.com$"),
            (r"^ü\.example\.com$", r"^\w+\.example\.com$"),
        ];
        for (a, b) in cases {
            assert!(!overlaps(a, b), "{a} and {b} must be disjoint");
            assert!(!overlaps(b, a), "{b} and {a} must be disjoint (order)");
        }
    }

    /// A pair the search cannot settle within the budget counts as an overlap, so the caller
    /// refuses it. The budget stops two deliberately expensive patterns.
    #[test]
    fn an_unprovable_pair_counts_as_overlap() {
        assert!(overlaps(r"^(a|b)*a(a|b){14}$", r"^(a|b)*b(a|b){14}$"));
    }

    /// The shared budget covers the whole validation, so a flood of regexes against one wildcard
    /// eventually reports an overlap instead of running without a bound.
    #[test]
    fn the_budget_is_shared_across_the_whole_check() {
        let wildcard = vhost("*.example.com");
        let mut budget = OVERLAP_BUDGET;
        let mut forbade = false;
        for i in 0..100_000 {
            let other = vhost(&format!(r"^app-{i}\.example\.org$"));
            if vhosts_overlap(&wildcard, &other, &mut budget) {
                forbade = true;
                break;
            }
        }
        assert!(
            forbade,
            "a disjoint flood must exhaust the budget and report an overlap"
        );
    }
}
