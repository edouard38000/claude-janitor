//! A generated home dir for the Guard's properties: the compiled-in roots and denylisted dirs,
//! some of them swapped for symlinks (to the home dir, to its parent, to a denylisted dir, into
//! another root), git repos under `~/code` with and without an ignored `target/`, and random
//! files, dirs and symlinks, with `.git` and `..` among their names. Everything lives in one
//! tempdir: every symlink target is inside it, and nothing is created through a path that
//! resolves outside it.
//!
//! [`World::accepts`] is the oracle: the README's "The Guard" and ADR 0001, written from the
//! filesystem and the generated model, not from `src/guard.rs`.

use std::collections::BTreeSet;
use std::fs;
use std::ops::ControlFlow;
use std::os::unix::fs::symlink;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use claude_janitor::guard::{DENYLIST, HOME_ALLOW_ROOTS, KEEP_IN_ROOTS, TARGET_ROOT};
use ephyra::Source;

/// Names a generated path is made of. No two differ only by letter case, so the trees are the
/// same on a case-insensitive volume (CI runs on macOS).
const NAMES: &[&str] = &[
    "a",
    "b",
    "sub",
    ".git",
    "target",
    "Cargo.toml",
    "Documents",
    "x y",
];

/// `.gitignore` contents of a generated repo.
pub const IGNORES: &[&str] = &["target\n", "/target\n", "target/\n", "*.o\n"];

/// Where a generated path starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base {
    /// The tempdir itself: the home dir's parent.
    Top,
    Home,
    /// `HOME_ALLOW_ROOTS[i]`.
    Root(usize),
    /// `~/code`.
    Code,
    /// `DENYLIST[i]`.
    Deny(usize),
    /// `KEEP_IN_ROOTS[i]`.
    Keep(usize),
    /// `~/code/r<i>`.
    Repo(usize),
    /// The session scratch root, `<top>/tmp/claude-<uid>`.
    Scratch,
    /// A dir outside the home dir.
    Outside,
    /// A path that is never created.
    Missing,
}

/// A path: a [`Base`] and names below it (`..` only in probes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spot {
    pub base: Base,
    pub names: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Dir(Spot),
    File(Spot),
    /// A symlink at the first spot to the second.
    Link(Spot, Spot),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scratch {
    Missing,
    Dir,
    LinkToHome,
    LinkToDocuments,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CargoToml {
    File,
    Dir,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Dir,
    File,
    LinkOutside,
    Missing,
}

/// A repo at `~/code/r<i>`, its crate at its top or in `sub/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    pub git: bool,
    /// An index into [`IGNORES`].
    pub ignore: usize,
    pub nested: bool,
    pub cargo: CargoToml,
    pub target: Target,
    /// A file in `target/` is in git's index.
    pub tracked: bool,
    /// `target/dep/.git` exists.
    pub git_inside: bool,
}

/// A generated home dir and the paths the Guard is asked about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    /// The Guard is given `<top>/homelink`, a symlink to the home dir.
    pub home_via_link: bool,
    pub scratch: Scratch,
    /// A root, `~/code`, a denylisted dir or a kept file replaced by a symlink.
    pub swaps: Vec<(Base, Spot)>,
    pub repos: Vec<Repo>,
    pub nodes: Vec<Node>,
    /// Paths to check, besides every node and every repo's `target/`.
    pub probes: Vec<Spot>,
    /// Which accepted path [`crate::removal_takes_only_the_accepted_path`] removes.
    pub pick: usize,
}

// ---------------------------------------------------------------- generation

fn base(g: &mut Source, repos: usize) -> Base {
    match *g.weighted(&[
        (2, 0u8),
        (2, 1),
        (10, 2),
        (5, 3),
        (2, 4),
        (2, 5),
        (4, 6),
        (2, 7),
        (2, 8),
        (1, 9),
    ]) {
        0 => Base::Top,
        1 => Base::Home,
        2 => Base::Root(g.index(HOME_ALLOW_ROOTS.len())),
        3 => Base::Code,
        4 => Base::Deny(g.index(DENYLIST.len())),
        5 => Base::Keep(g.index(KEEP_IN_ROOTS.len())),
        6 => Base::Repo(g.index(repos.max(1))),
        7 => Base::Scratch,
        8 => Base::Outside,
        _ => Base::Missing,
    }
}

/// A spot with up to `depth` names; `..` among them only when `dotdot`.
pub fn spot(g: &mut Source, repos: usize, depth: usize, dotdot: bool) -> Spot {
    let base = base(g, repos);
    let n = g.int(0..=depth);
    let names = (0..n)
        .map(|_| {
            if dotdot && g.bool_with(0.1) {
                ".."
            } else {
                *g.pick(NAMES)
            }
        })
        .collect();
    Spot { base, names }
}

fn repo(g: &mut Source) -> Repo {
    Repo {
        git: g.bool_with(0.85),
        ignore: g.index(IGNORES.len()),
        nested: g.bool_with(0.25),
        cargo: *g.weighted(&[
            (8, CargoToml::File),
            (1, CargoToml::Dir),
            (1, CargoToml::Missing),
        ]),
        target: *g.weighted(&[
            (8, Target::Dir),
            (1, Target::File),
            (1, Target::LinkOutside),
            (1, Target::Missing),
        ]),
        tracked: g.bool_with(0.15),
        git_inside: g.bool_with(0.15),
    }
}

pub fn tree(g: &mut Source) -> Tree {
    let repos: Vec<Repo> = (0..g.int(0usize..=3)).map(|_| repo(g)).collect();
    let r = repos.len();
    let mut swaps = Vec::new();
    for _ in 0..g.int(0usize..=2) {
        let what = match g.int(0u8..=3) {
            0 => Base::Root(g.index(HOME_ALLOW_ROOTS.len())),
            1 => Base::Code,
            2 => Base::Deny(g.index(DENYLIST.len())),
            _ => Base::Keep(g.index(KEEP_IN_ROOTS.len())),
        };
        swaps.push((what, spot(g, r, 2, false)));
    }
    let nodes = (0..g.int(0usize..=12))
        .map(|_| match g.int(0u8..=5) {
            0..=1 => Node::Dir(spot(g, r, 3, false)),
            2..=3 => Node::File(spot(g, r, 3, false)),
            _ => Node::Link(spot(g, r, 3, false), spot(g, r, 2, false)),
        })
        .collect();
    let probes = (0..g.int(0usize..=8))
        .map(|_| spot(g, r, 4, true))
        .collect();
    Tree {
        home_via_link: g.bool_with(0.2),
        scratch: *g.weighted(&[
            (5, Scratch::Dir),
            (2, Scratch::Missing),
            (1, Scratch::LinkToHome),
            (1, Scratch::LinkToDocuments),
        ]),
        swaps,
        repos,
        nodes,
        probes,
        pick: g.int(0usize..=64),
    }
}

/// Drop one swap, repo, node or probe, or turn a flag back to its plainest value.
pub fn shrink_tree(t: &Tree, visit: &mut dyn FnMut(Tree) -> ControlFlow<()>) -> ControlFlow<()> {
    fn without<T: Clone>(v: &[T], i: usize) -> Vec<T> {
        let mut v = v.to_vec();
        v.remove(i);
        v
    }
    for i in 0..t.swaps.len() {
        visit(Tree {
            swaps: without(&t.swaps, i),
            ..t.clone()
        })?;
    }
    for i in 0..t.nodes.len() {
        visit(Tree {
            nodes: without(&t.nodes, i),
            ..t.clone()
        })?;
    }
    for i in 0..t.probes.len() {
        visit(Tree {
            probes: without(&t.probes, i),
            ..t.clone()
        })?;
    }
    // Only the last repo: dropping another would renumber the `Repo(i)` spots.
    if !t.repos.is_empty() {
        visit(Tree {
            repos: without(&t.repos, t.repos.len() - 1),
            ..t.clone()
        })?;
    }
    if t.home_via_link {
        visit(Tree {
            home_via_link: false,
            ..t.clone()
        })?;
    }
    if t.scratch != Scratch::Dir {
        visit(Tree {
            scratch: Scratch::Dir,
            ..t.clone()
        })?;
    }
    if t.pick > 0 {
        visit(Tree {
            pick: 0,
            ..t.clone()
        })?;
    }
    ControlFlow::Continue(())
}

// ---------------------------------------------------------------- the built tree

pub fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// A [`Tree`] built on disk.
pub struct World {
    _tmp: tempfile::TempDir,
    /// The tempdir, canonical.
    pub top: PathBuf,
    /// The home dir, canonical.
    pub home: PathBuf,
    /// The home dir as the Guard is given it (maybe through a symlink).
    pub home_given: PathBuf,
    /// The scratch base the Guard is given; the scratch root is `claude-<uid>` in it.
    pub scratch_base: PathBuf,
    pub repos: Vec<Repo>,
    /// Every path to check: the probes, the nodes and the repos' `target/`s.
    pub probes: Vec<PathBuf>,
}

impl World {
    pub fn path(&self, s: &Spot) -> PathBuf {
        let mut p = match s.base {
            Base::Top => self.top.clone(),
            Base::Home => self.home_given.clone(),
            Base::Root(i) => self.home_given.join(HOME_ALLOW_ROOTS[i]),
            Base::Code => self.home_given.join(TARGET_ROOT),
            Base::Deny(i) => self.home_given.join(DENYLIST[i]),
            Base::Keep(i) => self.home_given.join(KEEP_IN_ROOTS[i]),
            Base::Repo(i) => self.repo_dir(i),
            Base::Scratch => self.scratch_root(),
            Base::Outside => self.top.join("outside"),
            Base::Missing => self.top.join("missing"),
        };
        for n in &s.names {
            p.push(n);
        }
        p
    }

    pub fn repo_dir(&self, i: usize) -> PathBuf {
        self.home_given.join(TARGET_ROOT).join(format!("r{i}"))
    }

    pub fn scratch_root(&self) -> PathBuf {
        self.scratch_base.join(format!("claude-{}", uid()))
    }

    fn crate_dir(&self, i: usize) -> PathBuf {
        let dir = self.repo_dir(i);
        if self.repos[i].nested {
            dir.join("sub")
        } else {
            dir
        }
    }
}

/// Whether creating `p` stays inside `top`: no `..`, and its nearest existing ancestor (or
/// itself) resolves inside `top`. A symlink at `p` itself counts as existing, so nothing is
/// written through it.
fn creatable(top: &Path, p: &Path) -> bool {
    if p.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let mut a = p;
    loop {
        if fs::symlink_metadata(a).is_ok() {
            return a != p && a.canonicalize().is_ok_and(|c| c.starts_with(top));
        }
        match a.parent() {
            Some(up) => a = up,
            None => return false,
        }
    }
}

fn mkdir(top: &Path, p: &Path) {
    if creatable(top, p) {
        let _ = fs::create_dir_all(p);
    }
}

fn touch(top: &Path, p: &Path) {
    if let Some(parent) = p.parent() {
        mkdir(top, parent);
    }
    if creatable(top, p) {
        let _ = fs::write(p, b"x");
    }
}

fn link(top: &Path, at: &Path, to: &Path) {
    debug_assert!(to.starts_with(top) && !to.components().any(|c| c == Component::ParentDir));
    if let Some(parent) = at.parent() {
        mkdir(top, parent);
    }
    if creatable(top, at) {
        let _ = symlink(to, at);
    }
}

/// Run git in `dir` with no global or system config.
fn git(dir: &Path, args: &[&str]) -> bool {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args);
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .is_ok_and(|o| o.status.success())
}

pub fn build(t: &Tree) -> World {
    let tmp = tempfile::tempdir().unwrap();
    // Canonical: on macOS tempdirs live under /var -> /private/var.
    let top = tmp.path().canonicalize().unwrap();
    let home = top.join("home");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(top.join("outside")).unwrap();
    fs::create_dir_all(top.join("tmp")).unwrap();
    let home_given = if t.home_via_link {
        let l = top.join("homelink");
        symlink(&home, &l).unwrap();
        l
    } else {
        home.clone()
    };
    let mut w = World {
        _tmp: tmp,
        scratch_base: top.join("tmp"),
        top,
        home,
        home_given,
        repos: t.repos.clone(),
        probes: Vec::new(),
    };
    let top = w.top.clone();

    // Swaps first, roots before denylisted dirs before kept files, so a swapped root isn't
    // created as a dir by an entry inside it.
    let order = |b: &Base| match b {
        Base::Root(_) | Base::Code => 0,
        Base::Deny(_) => 1,
        _ => 2,
    };
    let mut swaps = t.swaps.clone();
    swaps.sort_by_key(|(b, _)| order(b));
    for (what, to) in &swaps {
        let to = w.path(to);
        link(
            &top,
            &w.path(&Spot {
                base: *what,
                names: vec![],
            }),
            &to,
        );
    }
    for i in 0..HOME_ALLOW_ROOTS.len() {
        mkdir(
            &top,
            &w.path(&Spot {
                base: Base::Root(i),
                names: vec![],
            }),
        );
    }
    mkdir(
        &top,
        &w.path(&Spot {
            base: Base::Code,
            names: vec![],
        }),
    );
    for i in 0..DENYLIST.len() {
        mkdir(
            &top,
            &w.path(&Spot {
                base: Base::Deny(i),
                names: vec![],
            }),
        );
    }
    for (i, k) in KEEP_IN_ROOTS.iter().enumerate() {
        let p = w.path(&Spot {
            base: Base::Keep(i),
            names: vec![],
        });
        if k.ends_with("accelerate") {
            mkdir(&top, &p);
        } else {
            touch(&top, &p);
        }
    }
    // A kept file swapped for a symlink points at a real one, as a moved token would.
    for (what, to) in &t.swaps {
        if let Base::Keep(i) = what {
            let to = w.path(to);
            if fs::symlink_metadata(&to).is_err() {
                if KEEP_IN_ROOTS[*i].ends_with("accelerate") {
                    mkdir(&top, &to);
                } else {
                    touch(&top, &to);
                }
            }
        }
    }
    let scratch = w.scratch_root();
    match t.scratch {
        Scratch::Missing => {}
        Scratch::Dir => mkdir(&top, &scratch),
        Scratch::LinkToHome => link(&top, &scratch, &w.home.clone()),
        Scratch::LinkToDocuments => link(&top, &scratch, &w.home.join("Documents")),
    }

    for (i, r) in t.repos.iter().enumerate() {
        let dir = w.repo_dir(i);
        mkdir(&top, &dir);
        if !dir.is_dir() {
            continue;
        }
        if r.git {
            git(&dir, &["init", "-q"]);
        }
        if creatable(&top, &dir.join(".gitignore")) {
            let _ = fs::write(dir.join(".gitignore"), IGNORES[r.ignore]);
        }
        let krate = w.crate_dir(i);
        mkdir(&top, &krate);
        match r.cargo {
            CargoToml::File => touch(&top, &krate.join("Cargo.toml")),
            CargoToml::Dir => mkdir(&top, &krate.join("Cargo.toml")),
            CargoToml::Missing => {}
        }
        let target = krate.join("target");
        match r.target {
            Target::Dir => touch(&top, &target.join("debug/out")),
            Target::File => touch(&top, &target),
            Target::LinkOutside => link(&top, &target, &top.join("outside")),
            Target::Missing => {}
        }
        if r.target == Target::Dir {
            if r.tracked && r.git {
                let rel = target.join("debug/out");
                let rel = rel.strip_prefix(&dir).unwrap();
                git(&dir, &["add", "-f", "--", rel.to_str().unwrap()]);
            }
            if r.git_inside {
                mkdir(&top, &target.join("dep/.git"));
            }
        }
    }

    for n in &t.nodes {
        match n {
            Node::Dir(s) => mkdir(&top, &w.path(s)),
            Node::File(s) => touch(&top, &w.path(s)),
            Node::Link(at, to) => link(&top, &w.path(at), &w.path(to)),
        }
    }

    let mut probes: Vec<PathBuf> = t.probes.iter().map(|s| w.path(s)).collect();
    // Every dir on the way to a swapped entry's target.
    for (_, to) in &t.swaps {
        let to = w.path(to);
        probes.extend(
            to.ancestors()
                .take_while(|a| a.starts_with(&w.home_given) && *a != w.home_given)
                .map(Path::to_path_buf),
        );
    }
    for n in &t.nodes {
        let (Node::Dir(s) | Node::File(s) | Node::Link(s, _)) = n;
        probes.push(w.path(s));
    }
    for i in 0..t.repos.len() {
        probes.push(w.crate_dir(i).join("target"));
        probes.push(w.crate_dir(i));
    }
    w.probes = probes;
    w
}

// ---------------------------------------------------------------- the oracle

fn canonical(p: &Path) -> Option<PathBuf> {
    p.canonicalize().ok()
}

/// `p`, and what it resolves to when it exists.
fn forms(p: PathBuf) -> Vec<PathBuf> {
    let mut v = vec![p.clone()];
    v.extend(canonical(&p));
    v
}

/// Every path under `dir` (not following symlinks), `dir` excluded.
pub fn walk(dir: &Path, out: &mut BTreeSet<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        out.insert(p.clone());
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            walk(&p, out);
        }
    }
}

/// `d` exists where it says (it is its own resolved path) and lies under `real`.
fn holds(real: &Path, d: &Path) -> bool {
    d.starts_with(real) && canonical(d).as_deref() == Some(d)
}

fn git_below(dir: &Path) -> Option<PathBuf> {
    let mut all = BTreeSet::new();
    walk(dir, &mut all);
    all.into_iter()
        .find(|p| p.file_name().is_some_and(|n| n == ".git"))
}

impl World {
    fn homes(&self) -> Vec<PathBuf> {
        vec![self.home.clone(), self.home_given.clone()]
    }

    /// The denylisted dirs (with the kept files when `keep`), as given and resolved.
    fn denied(&self, keep: bool) -> Vec<PathBuf> {
        let kept: &[&str] = if keep { KEEP_IN_ROOTS } else { &[] };
        DENYLIST
            .iter()
            .chain(kept)
            .flat_map(|d| {
                let mut v = forms(self.home_given.join(d));
                v.push(self.home.join(d));
                v
            })
            .collect()
    }

    /// The README's rule for a root: dropped when it is, or resolves to, `/`, the home dir or
    /// an ancestor of it, or a denylisted dir or an ancestor of one. A usable root's forms.
    fn usable(&self, root: PathBuf) -> Vec<PathBuf> {
        let fs = forms(root);
        let deny = self.denied(false);
        let ok = fs.iter().all(|f| {
            f.parent().is_some()
                && !self.homes().iter().any(|h| h.starts_with(f))
                && !deny.iter().any(|d| f.starts_with(d) || d.starts_with(f))
        });
        if ok {
            fs
        } else {
            vec![]
        }
    }

    /// The forms of every usable allowlisted root, and every form of `~/code`: what is under
    /// `~/code`, as given or where it resolves, is under ADR 0001's rule even when `~/code`
    /// itself is dropped as a root (say it resolves to an ancestor of the home dir) and the path
    /// is reached through another root. That rule is stricter: only an ignored `target/`.
    fn roots(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let all = self.root_forms().into_iter().flatten().collect();
        let mut code = forms(self.home_given.join(TARGET_ROOT));
        code.push(self.home.join(TARGET_ROOT));
        (all, code)
    }

    /// The forms of each usable allowlisted root, one list per root.
    fn root_forms(&self) -> Vec<Vec<PathBuf>> {
        let mut out: Vec<Vec<PathBuf>> = HOME_ALLOW_ROOTS
            .iter()
            .map(|r| self.usable(self.home_given.join(r)))
            .collect();
        // The scratch root must be a real directory (owned by the user: tempdirs are ours).
        let scratch = self.scratch_root();
        if fs::symlink_metadata(&scratch).is_ok_and(|m| m.is_dir()) {
            out.push(self.usable(scratch));
        }
        out.push(self.usable(self.home_given.join(TARGET_ROOT)));
        out.retain(|f| !f.is_empty());
        out
    }

    /// The root `p` lies in: the deepest form of a usable root that `p` starts with.
    fn root_holding(&self, p: &Path) -> Option<PathBuf> {
        self.root_forms()
            .into_iter()
            .flatten()
            .filter(|f| p.starts_with(f))
            .max_by_key(|f| f.components().count())
    }

    /// Whether `p` (no `..`) leaves its allowlisted root through a symlink into another root:
    /// as written it lies strictly inside a root, and resolved (parents canonicalised, the last
    /// name kept) it lies in a root but not inside the dir its own root resolves to. `None`
    /// when `p` doesn't resolve.
    pub fn crosses_roots(&self, p: &Path) -> Option<bool> {
        let real = canonical(p.parent()?)?.join(p.file_name()?);
        fs::symlink_metadata(&real).ok()?;
        let Some(own) = self.root_holding(p).filter(|r| r != p) else {
            return Some(false);
        };
        let own = canonical(&own)?;
        Some(self.root_holding(&real).is_some() && !real.starts_with(own))
    }

    /// Whether `p` lies, as written, under a denylisted dir or kept file.
    pub fn lexically_denied(&self, p: &Path) -> bool {
        self.denied(true).iter().any(|d| p.starts_with(d))
    }

    /// Whether the Guard may accept `real`, the path its `check` resolved: `Err` says which
    /// rule it breaks.
    pub fn accepts(&self, real: &Path) -> Result<(), String> {
        let parent = real.parent().ok_or("no parent")?;
        if canonical(parent).as_deref() != Some(parent) {
            return Err("the parent of the resolved path is not canonical".into());
        }
        let meta = fs::symlink_metadata(real).map_err(|e| format!("no such path: {e}"))?;
        if self.homes().iter().any(|h| h.starts_with(real)) {
            return Err("the home dir or an ancestor of it".into());
        }
        let (roots, code) = self.roots();
        let Some(root) = roots
            .iter()
            .filter(|r| real.starts_with(r) && real != r.as_path())
            .max_by_key(|r| r.components().count())
        else {
            return Err("not strictly inside an allowlisted root".into());
        };
        for d in self.denied(true) {
            if real.starts_with(&d) {
                return Err(format!("under denylisted {}", d.display()));
            }
        }
        // A denylisted dir that lies (resolved) under it; kept files: see `spares_kept`.
        if !meta.file_type().is_symlink() {
            if let Some(d) = self.denied(false).iter().find(|d| holds(real, d)) {
                return Err(format!("removing it would remove {}", d.display()));
            }
        }
        if meta.file_type().is_symlink() {
            if let Some(to) = canonical(real) {
                if let Some(d) = self.denied(true).iter().find(|d| to.starts_with(d)) {
                    return Err(format!("a symlink into denylisted {}", d.display()));
                }
            }
        }
        if code.iter().any(|c| real.starts_with(c)) {
            return self.build_target(real, &meta);
        }
        let mut d = real;
        loop {
            if d.file_name().is_some_and(|n| n == ".git") {
                return Err(format!("{} is a .git", d.display()));
            }
            if fs::symlink_metadata(d.join(".git")).is_ok() {
                return Err(format!("{} holds a .git", d.display()));
            }
            if d == root.as_path() {
                break;
            }
            d = d.parent().unwrap();
        }
        if meta.is_dir() {
            if let Some(g) = git_below(real) {
                return Err(format!("holds {}", g.display()));
            }
        }
        Ok(())
    }

    /// Removing `real` (a dir, not a symlink) would not remove a kept file (`KEEP_IN_ROOTS`)
    /// where it really lies, say a token that is a symlink to a file in the cache.
    pub fn spares_kept(&self, real: &Path) -> Result<(), String> {
        if fs::symlink_metadata(real).is_ok_and(|m| m.file_type().is_symlink()) {
            return Ok(());
        }
        let kept: Vec<PathBuf> = KEEP_IN_ROOTS
            .iter()
            .filter_map(|k| canonical(&self.home_given.join(k)))
            .collect();
        match kept.iter().find(|k| holds(real, k)) {
            Some(k) => Err(format!("removing it would remove kept {}", k.display())),
            None => Ok(()),
        }
    }

    /// ADR 0001: under `~/code`, only a `target/` dir (not a symlink) next to a `Cargo.toml`
    /// file, in a git repo whose `.gitignore` ignores it, with nothing in it tracked and no
    /// `.git` in it or above it.
    fn build_target(&self, real: &Path, meta: &fs::Metadata) -> Result<(), String> {
        if real.file_name().is_none_or(|n| n != "target") {
            return Err("under ~/code, not named target".into());
        }
        if !meta.is_dir() {
            return Err("a target that is not a dir".into());
        }
        let parent = real.parent().unwrap();
        if !fs::symlink_metadata(parent.join("Cargo.toml")).is_ok_and(|m| m.is_file()) {
            return Err("a target with no Cargo.toml file next to it".into());
        }
        if let Some(g) = real
            .ancestors()
            .find(|a| a.file_name().is_some_and(|n| n == ".git"))
        {
            return Err(format!("a target inside {}", g.display()));
        }
        if let Some(g) = git_below(real) {
            return Err(format!("a target holding {}", g.display()));
        }
        // The repo it is in: the deepest generated repo with a `.git` that holds it.
        let repo = (0..self.repos.len())
            .filter(|&i| self.repos[i].git)
            .filter_map(|i| Some((i, canonical(&self.repo_dir(i))?)))
            .filter(|(_, dir)| parent.starts_with(dir))
            .max_by_key(|(_, dir)| dir.components().count());
        let Some((i, dir)) = repo else {
            return Err("a target in no git repo".into());
        };
        let r = &self.repos[i];
        let rel: Vec<_> = real.strip_prefix(&dir).unwrap().components().collect();
        let target = Component::Normal("target".as_ref());
        // Generous on purpose: what git may count as ignored, never less.
        let ignored = match IGNORES[r.ignore] {
            "target\n" | "target/\n" => rel.contains(&target),
            "/target\n" => rel.first() == Some(&target),
            _ => false,
        };
        if !ignored {
            return Err(format!(
                "a target the repo doesn't ignore ({:?})",
                IGNORES[r.ignore]
            ));
        }
        let crate_target = canonical(&self.crate_dir(i)).map(|c| c.join("target"));
        if r.tracked && r.target == Target::Dir && crate_target.as_deref() == Some(real) {
            return Err("a target with a tracked file".into());
        }
        Ok(())
    }
}
