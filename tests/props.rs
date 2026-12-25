//! Property tests with Ephyra (#31) for the deletion safety core: the Guard (`src/guard.rs`),
//! the In-use check's parsers (`src/in_use.rs`), `parse_etime` (`src/package_caches.rs`) and the
//! Per-run cap (`src/runner.rs`).
//!
//! Every Guard property builds a generated home dir in a tempdir ([`tree`]): nothing touches
//! the real home dir, and every symlink in it points inside the tempdir.
//!
//! One property is not about deletion: the PATH in the LaunchAgent's plist (`src/launchd.rs`).
//!
//! The defaults below keep CI fast; CI runs them on a fixed `EPHYRA_SEED`, and
//! `nightly-props.yml` on a new seed each night with more inputs. A longer local run:
//! `EPHYRA_TESTS=2000 EPHYRA_BUDGET_MS=300000 cargo test --test props`.
//! A failure prints an `EPHYRA_REPLAY=seed:iteration` line that reruns exactly that case.
//!
//! A normal run replays and saves its counterexamples in the tracked `.ephyra/regressions/`.
//! A long run (the ignored `__ephyra_check_*` tests Ephyra adds, run with
//! `cargo test --test props -- --ignored`) keeps its own in `.ephyra/long-runs/`, which git
//! ignores and normal runs don't read: see [`props`]. `-- --ignored` also runs the properties
//! ignored for a known bug, which fail until it is fixed.

use std::collections::BTreeSet;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::Duration;

use claude_janitor::clock::SystemClock;
use claude_janitor::command::SystemRunner;
use claude_janitor::config;
use claude_janitor::disk::DiskProbe;
use claude_janitor::guard::{Guard, Refusal};
use claude_janitor::in_use::{
    is_session_number, is_uuid, overlaps, parse_who, session_number, slug_within, uuids_in, Who,
};
use claude_janitor::launchd::{path_in, plist, AgentPaths};
use claude_janitor::package_caches::parse_etime;
use claude_janitor::runlog::RunLog;
use claude_janitor::runner::{floor_unreachable, Runner};
use ephyra::prelude::*;

mod common;
#[path = "props/text.rs"]
mod text;
#[path = "props/tree.rs"]
mod tree;

use tree::{Spot, Tree, World};

// ---------------------------------------------------------------- generators

fn trees() -> BoxGen<Tree> {
    tree::tree.with_shrink(tree::shrink_tree).boxed()
}

/// How config narrows the Guard: `allow_roots` (if any) and `extra_deny`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Narrow {
    allow: Option<Vec<Spot>>,
    deny: Vec<Spot>,
}

fn narrowings() -> BoxGen<(Tree, Narrow)> {
    (|g: &mut Source| {
        let t = tree::tree(g);
        let n = t.repos.len();
        // Often a dir on the way to a node or probe of the tree, so the narrowed roots and
        // denied dirs sit inside built-in roots, above (or below) a `.git` or a symlink.
        let known: Vec<Spot> = t
            .nodes
            .iter()
            .map(|n| match n {
                tree::Node::Dir(s) | tree::Node::File(s) | tree::Node::Link(s, _) => s.clone(),
            })
            .chain(t.probes.iter().cloned())
            .collect();
        let spots = |g: &mut Source, k: usize| -> Vec<Spot> {
            (0..g.int(0..=k))
                .map(|_| {
                    if !known.is_empty() && g.bool_with(0.6) {
                        let mut s = g.pick(&known).clone();
                        let keep = g.int(0..=s.names.len());
                        s.names.truncate(keep);
                        s
                    } else {
                        tree::spot(g, n, 3, true)
                    }
                })
                .collect()
        };
        let allow = g.bool_with(0.7).then(|| spots(g, 4));
        let deny = spots(g, 3);
        (t, Narrow { allow, deny })
    })
    .with_shrink(
        |(t, n): &(Tree, Narrow), visit: &mut dyn FnMut((Tree, Narrow)) -> ControlFlow<()>| {
            tree::shrink_tree(t, &mut |t| visit((t, n.clone())))?;
            for i in 0..n.deny.len() {
                let mut deny = n.deny.clone();
                deny.remove(i);
                visit((t.clone(), Narrow { deny, ..n.clone() }))?;
            }
            if let Some(allow) = &n.allow {
                for i in 0..allow.len() {
                    let mut allow = allow.clone();
                    allow.remove(i);
                    visit((
                        t.clone(),
                        Narrow {
                            allow: Some(allow),
                            ..n.clone()
                        },
                    ))?;
                }
            }
            ControlFlow::Continue(())
        },
    )
    .boxed()
}

// ---------------------------------------------------------------- config

/// Where a normal run replays and saves counterexamples: tracked, so a bug found once stays
/// checked on every run.
const REGRESSIONS: &str = ".ephyra/regressions";

/// Where a long run saves its counterexamples: ignored by git and never read by a normal run,
/// so a long run leaves no change a builder could commit by mistake.
const LONG_RUN_REGRESSIONS: &str = ".ephyra/long-runs";

/// How long the long run of a property that builds trees on disk keeps drawing inputs.
const SLOW_LONG_RUN: Duration = Duration::from_secs(120);

/// The ignored test Ephyra adds for a property's long run is `__ephyra_check_<property>`, and
/// it builds its config from the same expression as the property. The test harness names the
/// thread a test runs on after the test, which is the only thing that tells the two apart.
fn regressions_dir() -> &'static str {
    let long_run = std::thread::current().name().is_some_and(|test| {
        test.rsplit("::")
            .next()
            .unwrap_or(test)
            .starts_with("__ephyra_check_")
    });
    if long_run {
        LONG_RUN_REGRESSIONS
    } else {
        REGRESSIONS
    }
}

/// The config of every property: `tests` inputs, with its counterexamples in the folder of the
/// run it's in ([`regressions_dir`]).
fn props(tests: u64) -> Config {
    Config::default()
        .tests(tests)
        .regressions_dir(regressions_dir())
}

/// The config of a property that builds a tree on disk: `tests` inputs, within
/// [`SLOW_LONG_RUN`] in its long run.
fn slow(tests: u64) -> Config {
    let config = props(tests);
    if regressions_dir() == LONG_RUN_REGRESSIONS {
        config.budget(SLOW_LONG_RUN)
    } else {
        config
    }
}

#[test]
fn long_runs_keep_their_counterexamples_out_of_the_tracked_regressions() {
    assert_eq!(props(1).regressions.dir, Path::new(REGRESSIONS));
    assert!(props(1).regressions.replay);
    for (thread, folder) in [
        ("props::__ephyra_check_guard_x", LONG_RUN_REGRESSIONS),
        ("__ephyra_check_guard_x", LONG_RUN_REGRESSIONS),
        ("guard_x", REGRESSIONS),
        ("a__ephyra_check_b", REGRESSIONS),
    ] {
        let dir = std::thread::Builder::new()
            .name(thread.into())
            .spawn(|| slow(1).regressions.dir)
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(dir, Path::new(folder), "on thread {thread}");
    }
}

/// Every property takes its config from [`props`] or [`slow`], so none has a long run that
/// writes into the tracked regressions.
#[test]
fn every_property_picks_its_regressions_folder() {
    let source = include_str!("props.rs");
    let attribute = concat!("#[ephyra", "::test(");
    let properties: Vec<&str> = source
        .lines()
        .filter(|l| l.trim_start().starts_with(attribute))
        .collect();
    assert!(
        properties.len() >= 10,
        "found {} properties",
        properties.len()
    );
    for line in properties {
        let config = &line.trim_start()[attribute.len()..];
        assert!(
            config.starts_with("config = props(") || config.starts_with("config = slow("),
            "a property without props() or slow(): {line}"
        );
    }
}

// ---------------------------------------------------------------- the Guard

fn builtin(w: &World) -> Guard {
    Guard::builtin(&w.home_given, &w.scratch_base, tree::uid())
}

/// Property 1. The Guard accepts a path only when it is strictly inside one allowlisted root,
/// outside every denylisted dir and kept file, has no `.git` between it and the root, and under
/// `~/code` is only an ignored `target/` next to a `Cargo.toml` (README "The Guard", ADR 0001).
/// Its trees have symlinks, `..`, `.git` dirs, and roots symlinked to the home dir, to its
/// parent and to denylisted dirs.
#[ephyra::test(config = slow(150), gen = trees())]
fn guard_accepts_only_what_the_rules_allow(t: Tree) -> TestResult {
    let w = tree::build(&t);
    let guard = builtin(&w);
    let mut accepted = 0;
    let mut targets = 0;
    for p in &w.probes {
        let dotdot = p.components().any(|c| c == std::path::Component::ParentDir);
        match guard.check(p) {
            Ok(real) => {
                if dotdot {
                    return TestResult::fail(format!("accepted {} with a `..`", p.display()));
                }
                // The parent resolved, the last name kept as is (a symlink is not followed).
                let resolved = p
                    .parent()
                    .and_then(|d| d.canonicalize().ok())
                    .zip(p.file_name())
                    .map(|(d, n)| d.join(n));
                if resolved.as_ref() != Some(&real) {
                    return TestResult::fail(format!(
                        "{} resolved to {}, not {resolved:?}",
                        p.display(),
                        real.display()
                    ));
                }
                if let Err(why) = w.accepts(&real) {
                    return TestResult::fail(format!(
                        "accepted {} (resolved to {}): {why}",
                        p.display(),
                        real.display()
                    ));
                }
                accepted += 1;
                if real.starts_with(w.home.join("code")) {
                    targets += 1;
                }
            }
            Err(Refusal::ParentComponent) if dotdot => {}
            Err(e) if dotdot => {
                return TestResult::fail(format!("{} has a `..` but got {e:?}", p.display()))
            }
            Err(Refusal::ParentComponent) => {
                return TestResult::fail(format!("`..` refusal of {}", p.display()))
            }
            Err(_) => {}
        }
    }
    if guard.check(Path::new("relative/path")) != Err(Refusal::NotAbsolute) {
        return TestResult::fail("a relative path wasn't refused as such");
    }
    classify(accepted == 0, "nothing accepted");
    cover(accepted > 0, "something accepted");
    cover(targets > 0, "a target/ under ~/code accepted");
    classify(
        !t.swaps.is_empty(),
        "a root or denylisted dir swapped for a symlink",
    );
    classify(t.home_via_link, "home given through a symlink");
    TestResult::Pass
}

/// A path that leaves its root through a symlink into another allowlisted root is refused as
/// `SymlinkEscape` (README "The Guard", #35), unless it is denylisted as written. Its trees
/// swap roots for symlinks into other roots and link dirs from one root into another.
#[ephyra::test(config = slow(150), gen = trees())]
fn a_path_into_another_root_is_an_escape(t: Tree) -> TestResult {
    let w = tree::build(&t);
    let guard = builtin(&w);
    let mut crossings = 0;
    for p in &w.probes {
        if p.components().any(|c| c == std::path::Component::ParentDir) {
            continue;
        }
        if w.crosses_roots(p) != Some(true) {
            continue;
        }
        crossings += 1;
        match guard.check(p) {
            Err(Refusal::SymlinkEscape(_)) => {}
            Err(Refusal::Denylisted(_)) if w.lexically_denied(p) => {}
            got => {
                return TestResult::fail(format!(
                    "{} leaves its root into another, got {got:?}",
                    p.display()
                ))
            }
        }
    }
    cover(crossings > 0, "a path into another root");
    TestResult::Pass
}

/// The crossing oracle and the Guard agree on a fixed tree (#35): at the CI size the generated
/// trees seldom link one root into another, so this fails if crossings stop being seen.
#[test]
fn a_fixed_tree_has_a_path_into_another_root() {
    use tree::{Base, Node, Scratch};
    let at = |base, names: &[&'static str]| Spot {
        base,
        names: names.to_vec(),
    };
    let uv = Base::Root(0);
    let torch = Base::Root(4);
    let t = Tree {
        home_via_link: false,
        scratch: Scratch::Dir,
        swaps: vec![],
        repos: vec![],
        nodes: vec![
            Node::File(at(torch, &["a", "b"])),
            Node::Link(at(uv, &["sub"]), at(torch, &["a"])),
        ],
        probes: vec![],
        pick: 0,
    };
    let w = tree::build(&t);
    let guard = builtin(&w);
    let crossing = w.path(&at(uv, &["sub", "b"]));
    assert_eq!(w.crosses_roots(&crossing), Some(true));
    assert!(matches!(
        guard.check(&crossing),
        Err(Refusal::SymlinkEscape(_))
    ));
    // The link itself and the file where it lies are no crossings, and are accepted.
    for p in [at(uv, &["sub"]), at(torch, &["a", "b"])] {
        let p = w.path(&p);
        assert_eq!(w.crosses_roots(&p), Some(false), "{}", p.display());
        assert!(guard.check(&p).is_ok(), "{}", p.display());
    }
}

/// The oracle and the generated trees do what the properties need: on a fixed tree, the Guard
/// accepts a cache file and an ignored `target/`, and refuses what the README refuses
/// (Ephyra's `cover` only reports, so this is what fails if accepts stop happening).
#[test]
fn a_fixed_tree_has_accepts_and_refusals() {
    use tree::{Base, CargoToml, Node, Repo, Scratch, Target};
    let at = |base, names: &[&'static str]| Spot {
        base,
        names: names.to_vec(),
    };
    let t = Tree {
        home_via_link: false,
        scratch: Scratch::Dir,
        swaps: vec![],
        repos: vec![Repo {
            git: true,
            ignore: 0,
            nested: false,
            cargo: CargoToml::File,
            target: Target::Dir,
            tracked: false,
            git_inside: false,
        }],
        nodes: vec![
            Node::File(at(Base::Root(0), &["a"])),
            Node::File(at(Base::Repo(0), &["src"])),
            Node::File(at(Base::Deny(1), &["a"])),
            Node::Dir(at(Base::Root(1), &["b", ".git"])),
        ],
        probes: vec![],
        pick: 0,
    };
    let w = tree::build(&t);
    let guard = builtin(&w);
    for (spot, accept) in [
        (at(Base::Root(0), &["a"]), true),
        (at(Base::Repo(0), &["target"]), true),
        (at(Base::Repo(0), &["src"]), false),
        (at(Base::Repo(0), &[]), false),
        (at(Base::Code, &[]), false),
        (at(Base::Deny(1), &["a"]), false),
        (at(Base::Root(1), &["b"]), false),
        (at(Base::Root(1), &["b", ".git"]), false),
        (at(Base::Root(0), &[]), false),
        (at(Base::Home, &[]), false),
    ] {
        let p = w.path(&spot);
        let got = guard.check(&p);
        assert_eq!(got.is_ok(), accept, "{}: {got:?}", p.display());
        if let Ok(real) = got {
            assert_eq!(w.accepts(&real), Ok(()), "{}", p.display());
        }
    }
}

/// The removal half of property 1: removing a path the Guard (and the oracle) accepted takes
/// that path and what is under it, and nothing else in the tree.
#[ephyra::test(config = slow(100), gen = trees())]
fn removal_takes_only_the_accepted_path(t: Tree) -> TestResult {
    let w = tree::build(&t);
    let guard = builtin(&w);
    let mut accepted: Vec<(&PathBuf, PathBuf)> = Vec::new();
    for p in &w.probes {
        if let Ok(real) = guard.check(p) {
            // The oracle must agree first: a Guard bug must not reach a real removal.
            if let Err(why) = w.accepts(&real) {
                return TestResult::fail(format!("accepted {}: {why}", p.display()));
            }
            accepted.push((p, real));
        }
    }
    classify(accepted.is_empty(), "nothing to remove");
    let Some((p, real)) = accepted.get(t.pick % accepted.len().max(1)) else {
        return TestResult::Pass;
    };
    let mut before = BTreeSet::new();
    tree::walk(&w.top, &mut before);
    let result = guard.remove(p);
    let mut after = BTreeSet::new();
    tree::walk(&w.top, &mut after);
    if let Some(new) = after.difference(&before).next() {
        return TestResult::fail(format!("removal created {}", new.display()));
    }
    if let Some(gone) = before.difference(&after).find(|q| !q.starts_with(real)) {
        return TestResult::fail(format!(
            "removing {} also removed {}",
            real.display(),
            gone.display()
        ));
    }
    match result {
        Ok(_) if std::fs::symlink_metadata(real).is_ok() => TestResult::fail(format!(
            "{} is still there after its removal",
            real.display()
        )),
        Ok(_) => TestResult::Pass,
        Err(e) => TestResult::fail(format!("removing accepted {}: {e}", real.display())),
    }
}

/// Removing a path the Guard accepted never removes a kept file (the Hugging Face token,
/// stored tokens, accelerate config) where it really lies: a kept entry that is a symlink to a
/// file in the cache keeps that file.
#[ephyra::test(config = slow(150), gen = trees())]
fn removal_spares_kept_files(t: Tree) -> TestResult {
    let w = tree::build(&t);
    let guard = builtin(&w);
    for p in &w.probes {
        if let Ok(real) = guard.check(p) {
            if let Err(why) = w.spares_kept(&real) {
                return TestResult::fail(format!("accepted {}: {why}", real.display()));
            }
        }
    }
    classify(
        t.swaps
            .iter()
            .any(|(b, _)| matches!(b, tree::Base::Keep(_))),
        "a kept file swapped for a symlink",
    );
    TestResult::Pass
}

/// Property 2. Narrowing a Guard never widens what it accepts: whatever the narrowed Guard
/// accepts, the built-in one accepts as the same path, and it is under no `extra_deny` entry;
/// its roots all lie inside built-in ones.
#[ephyra::test(config = slow(150), gen = narrowings())]
fn narrowing_never_widens(t: Tree, n: Narrow) -> TestResult {
    let w = tree::build(&t);
    let wide = builtin(&w);
    let allow: Option<Vec<PathBuf>> = n
        .allow
        .as_ref()
        .map(|a| a.iter().map(|s| w.path(s)).collect());
    let deny: Vec<PathBuf> = n.deny.iter().map(|s| w.path(s)).collect();
    let narrow = wide.clone().narrowed(allow.as_deref(), &deny);
    for r in narrow.allow_roots() {
        if !wide.allow_roots().iter().any(|b| r.starts_with(b)) {
            return TestResult::fail(format!("narrowing added root {}", r.display()));
        }
    }
    let denied: Vec<PathBuf> = deny
        .iter()
        .flat_map(|d| [Some(d.clone()), d.canonicalize().ok()])
        .flatten()
        .filter(|d| !d.components().any(|c| c == std::path::Component::ParentDir))
        .collect();
    let mut accepted = 0;
    let mut narrowed_away = 0;
    for p in &w.probes {
        let got = narrow.check(p);
        let was = wide.check(p);
        match (&got, &was) {
            (Ok(real), Ok(wide_real)) if real == wide_real => {
                accepted += 1;
                if let Some(d) = denied.iter().find(|d| real.starts_with(d)) {
                    return TestResult::fail(format!(
                        "accepted {} under extra_deny {}",
                        real.display(),
                        d.display()
                    ));
                }
            }
            (Ok(real), _) => {
                return TestResult::fail(format!(
                    "narrowed Guard accepts {} as {}, built-in one says {was:?}",
                    p.display(),
                    real.display()
                ))
            }
            (Err(_), Ok(_)) => narrowed_away += 1,
            (Err(_), Err(_)) => {}
        }
    }
    cover(accepted > 0, "the narrowed Guard accepts something");
    cover(
        narrowed_away > 0,
        "narrowing refuses something the built-in Guard accepts",
    );
    classify(n.allow.is_none(), "extra_deny only");
    TestResult::Pass
}

// ---------------------------------------------------------------- the In-use check

/// Property 3a. A `who` line cargo-queue writes reads back as the `Who` it was written from.
#[ephyra::test(config = props(2000), gen = text::who)]
fn parse_who_round_trips(who: (Who, &'static str)) -> TestResult {
    let (w, date) = who;
    classify(w.queue_pid.is_some(), "new format");
    let line = text::format_who(&w, date);
    match parse_who(&line) {
        Some(back) if back == w => TestResult::Pass,
        got => TestResult::fail(format!("{line:?} read as {got:?}")),
    }
}

/// Property 3b. `parse_who` never panics, on any text.
#[ephyra::test(config = props(2000), gen = text::who_text)]
fn parse_who_never_panics(s: String) -> bool {
    let got = parse_who(&s);
    classify(got.is_some(), "parsed");
    got.is_none_or(|w| w.cwd.is_absolute())
}

/// Property 3c. `slug_within` is reflexive.
#[ephyra::test(config = props(500), gen = text::slug)]
fn slug_within_is_reflexive(a: String) -> bool {
    slug_within(&a, &a)
}

/// Property 3d. `slug_within(a, b)` holds when `a` is `b` or continues it at a `-`, and never
/// when `a` continues `b` mid-name.
#[ephyra::test(config = props(2000), gen = (text::slug, text::slug))]
fn slug_within_respects_boundaries(b: String, rest: String) -> TestResult {
    let a = format!("{b}{rest}");
    let within = slug_within(&a, &b);
    let at_boundary = rest.is_empty() || rest.starts_with('-') || b.ends_with('-');
    classify(within, "within");
    if within != at_boundary {
        return TestResult::fail(format!("slug_within({a:?}, {b:?}) = {within}"));
    }
    // Something that doesn't start with `b` is never within it, nor is a shorter slug.
    let other = format!("x{a}");
    if !b.is_empty() && slug_within(&other, &b) {
        return TestResult::fail(format!("{other:?} within {b:?}"));
    }
    if !rest.is_empty() && slug_within(&b, &a) {
        return TestResult::fail(format!("{b:?} within the longer {a:?}"));
    }
    TestResult::Pass
}

/// Property 3e. `overlaps` is symmetric, reflexive, and holds for a folder and anything in it.
#[ephyra::test(config = props(2000), gen = (text::path, text::path))]
fn overlaps_is_symmetric(a: PathBuf, b: PathBuf) -> bool {
    classify(overlaps(&a, &b), "overlapping");
    // `join` with an absolute path replaces: join what is below the root.
    let below = b.strip_prefix("/").unwrap_or(&b);
    overlaps(&a, &b) == overlaps(&b, &a)
        && overlaps(&a, &a)
        && overlaps(&a, &a.join(below))
        && overlaps(&a.join(below), &a)
}

/// `uuids_in` finds every uuid in the command lines, lowercased, and nothing that isn't one.
#[ephyra::test(config = props(2000), gen = text::lines)]
fn uuids_in_finds_every_uuid(input: (Vec<String>, Vec<String>)) -> TestResult {
    let (lines, uuids) = input;
    let found = uuids_in(&lines);
    let lower: Vec<String> = lines.iter().map(|l| l.to_ascii_lowercase()).collect();
    for u in &uuids {
        if !is_uuid(u) {
            return TestResult::fail(format!("is_uuid refuses {u}"));
        }
        if !found.contains(&u.to_ascii_lowercase()) {
            return TestResult::fail(format!("missed {u} in {lines:?}: {found:?}"));
        }
    }
    for f in &found {
        if !is_uuid(f)
            || f.to_ascii_lowercase() != *f
            || !lower.iter().any(|l| l.contains(f.as_str()))
        {
            return TestResult::fail(format!("found {f:?}, not a uuid of {lines:?}"));
        }
    }
    classify(uuids.is_empty(), "no uuid");
    TestResult::Pass
}

/// `session_number` always makes a name the Session scratch Bucket knows as one.
#[ephyra::test(config = props(1000), gen = text::uuid)]
fn session_numbers_are_recognised(uuid: String) -> bool {
    is_session_number(&session_number(&uuid))
}

// ---------------------------------------------------------------- the LaunchAgent's plist

/// `report` reads back the PATH that `install` wrote, whatever is in it or in the paths before it.
#[ephyra::test(config = props(1000), gen = (text::plist_text, text::plist_text))]
fn the_plist_gives_its_path_back(path: String, program: String) -> bool {
    let mut paths = AgentPaths::from_home(Path::new("/Users/ed"));
    paths.path = path.clone();
    let text = plist(Path::new(&program), &paths);
    classify(path.contains(['&', '<', '>', '"']), "escaped");
    path_in(&text) == Some(path)
}

// ---------------------------------------------------------------- parse_etime

/// Property 4. `parse_etime` never panics, whatever numbers `ps` (or anything else) prints.
#[ephyra::test(config = props(2000), gen = text::etime)]
fn parse_etime_never_panics(s: String) -> bool {
    classify(parse_etime(&s).is_some(), "parsed");
    true
}

/// The same total in `u128`, where no `ps` field can overflow it.
fn etime_secs_u128(s: &str) -> Option<u128> {
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, s),
    };
    let parts: Vec<u64> = rest
        .split(':')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let (h, m, sec) = match parts[..] {
        [m, s] => (0, m, s),
        [h, m, s] => (h, m, s),
        _ => return None,
    };
    let [days, h, m, sec] = [days, h, m, sec].map(u128::from);
    Some(((days * 24 + h) * 60 + m) * 60 + sec)
}

/// #33: `parse_etime` gives the exact total when it fits in a `u64` of
/// seconds and `None` when it doesn't, never a wrapped value.
#[ephyra::test(config = props(2000), gen = text::etime)]
fn parse_etime_never_wraps(s: String) -> TestResult {
    let want = etime_secs_u128(&s).and_then(|v| u64::try_from(v).ok());
    classify(want.is_none() && etime_secs_u128(&s).is_some(), "too large");
    match parse_etime(&s) {
        got if got == want.map(Duration::from_secs) => TestResult::Pass,
        got => TestResult::fail(format!("{s:?} read as {got:?}, want {want:?}s")),
    }
}

/// `parse_etime` reads what `ps -o etime` prints as the time it stands for.
#[ephyra::test(config = props(2000), gen = text::etime_in_range)]
fn parse_etime_reads_what_ps_prints(input: (String, u64)) -> TestResult {
    let (s, secs) = input;
    match parse_etime(&s) {
        Some(d) if d == Duration::from_secs(secs) => TestResult::Pass,
        got => TestResult::fail(format!("{s:?} read as {got:?}, not {secs}s")),
    }
}

// ---------------------------------------------------------------- the Per-run cap

/// 10 GB free, whatever is freed: always below the 60 GB Floor.
struct LowDisk;

impl DiskProbe for LowDisk {
    fn free_bytes(&self) -> io::Result<u64> {
        Ok(10_000_000_000)
    }
}

/// A cap of whole GBs and items of half GBs: some fill the cap exactly, some are bigger.
fn cap_and_items(g: &mut Source) -> (u32, Vec<u64>) {
    let items = (0..g.int(0usize..=8))
        .map(|_| g.int(1u64..=60) * 500_000_000)
        .collect();
    (g.int(1u32..=20), items)
}

/// Property 5. A Run passes over the items bigger than its whole cap and takes the others in
/// order, up to the first that doesn't fit what is left of the cap: that one and all after it wait
/// for the next Run. So it never frees more than its cap. And it says that it can't reach the
/// Floor exactly when it should: always when it could free nothing, never while a later Run could
/// still take an item.
#[ephyra::test(config = props(300), gen = cap_and_items)]
fn a_run_takes_items_in_order_up_to_its_cap(input: (u32, Vec<u64>)) -> TestResult {
    let (cap_gb, sizes) = input;
    let tmp = tempfile::tempdir().unwrap();
    let config = config::Config {
        per_run_cap_gb: cap_gb.into(),
        ..Default::default()
    };
    let rec = Runner {
        config: &config,
        probe: &LowDisk,
        clock: &SystemClock,
        guard: &Guard::builtin(tmp.path(), tmp.path(), tree::uid()),
        commands: &SystemRunner,
        in_use: &common::quiet_in_use(tmp.path().join("no-sessions")),
        buckets: vec![Box::new(common::Items("items", sizes.clone()))],
        log: &RunLog::new(tmp.path().join("runs.jsonl")),
        lock_path: tmp.path().join("run.lock"),
    }
    .run(false)
    .unwrap();

    let cap = config.cap_bytes();
    let freed: Vec<u64> = rec
        .actions
        .iter()
        .filter(|a| a.outcome == "freed")
        .map(|a| a.bytes)
        .collect();
    // What some Run can take, then how much of it, from the front, fits this Run's cap.
    let takeable: Vec<u64> = sizes.iter().copied().filter(|s| *s <= cap).collect();
    let mut total = 0;
    let want: Vec<u64> = takeable
        .iter()
        .copied()
        .take_while(|s| {
            total += s;
            total <= cap
        })
        .collect();
    let waiting = &takeable[want.len()..];
    let warns = floor_unreachable(&rec);
    cover(takeable.len() < sizes.len(), "an item bigger than the cap");
    cover(!waiting.is_empty(), "an item left for the next Run");
    if rec.freed_total > cap {
        return TestResult::fail(format!("freed {} with a cap of {cap}", rec.freed_total));
    }
    if freed != want {
        return TestResult::fail(format!(
            "freed {freed:?}, not {want:?}, with a cap of {cap}"
        ));
    }
    if warns && !waiting.is_empty() {
        return TestResult::fail(format!("warns with {waiting:?} left and a cap of {cap}"));
    }
    if rec.freed_total == 0 && !warns {
        return TestResult::fail(format!("freed nothing and says only {}", rec.stop_reason));
    }
    TestResult::Pass
}
