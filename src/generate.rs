//! The `generate` command: discovers terragrunt projects and writes the
//! Atlantis repo config. A port of `cmd/generate.go`, kept structurally
//! close to the original so its behaviour (quirks included) carries over.

use crate::config_guard;
use crate::engine_cli::{self, Engine};
use crate::gosort;
use crate::paths;
use crate::stacks;
use crate::tfmod;
use crate::tg::{self, Ctx, engine};
use crate::value::{Res, Value};
use crate::yaml::{self, Y};
use dashmap::DashMap;
use rayon::prelude::*;
use regex::Regex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, LazyLock, OnceLock};

#[derive(Debug, Clone, Default)]
pub struct Opts {
    /// Absolute path of the repository root, with a trailing slash.
    pub git_root: String,
    pub autoplan: bool,
    pub automerge: bool,
    pub ignore_parent_terragrunt: bool,
    pub ignore_dependency_blocks: bool,
    /// Cli engine only: watch a dependency that is a parent directory by
    /// its own files, not by everything under it.
    pub disable_watch_ancestor_dependencies_recursively: bool,
    /// `auto`, `library` or `cli`.
    pub engine: String,
    pub parallel: bool,
    pub create_workspace: bool,
    pub create_project_name: bool,
    pub default_terraform_version: String,
    pub default_terraform_distribution: String,
    pub git_filter: String,
    pub delete_source_branch_on_merge: bool,
    pub default_workflow: String,
    pub filter_paths: Vec<String>,
    pub output_path: String,
    pub preserve_workflows: bool,
    pub preserve_projects: bool,
    pub cascade_dependencies: bool,
    pub default_apply_requirements: Vec<String>,
    pub num_executors: usize,
    pub project_hcl_files: Vec<String>,
    pub create_hcl_project_childs: bool,
    pub create_hcl_project_external_childs: bool,
    pub use_project_markers: bool,
    pub execution_order_groups: bool,
    pub depends_on: bool,
    pub exclude_paths: Vec<String>,
    pub allow_config_command_execution: bool,
    pub allow_unmatched_filters: bool,
    pub enable_stacks: bool,
    pub stack_workflow: String,
    /// Relative to the repository root unless absolute.
    pub stack_definition_file: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Project {
    pub dir: String,
    pub workflow: String,
    pub workspace: String,
    pub name: String,
    pub autoplan_enabled: bool,
    /// `None` only for projects carried over from an old config that had
    /// no list at all.
    pub when_modified: Option<Vec<String>>,
    pub terraform_version: String,
    pub terraform_distribution: String,
    pub apply_requirements: Option<Vec<String>>,
    pub execution_order_group: Option<i64>,
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct ResolvedLocals {
    workflow: String,
    apply_requirements: Option<Vec<String>>,
    extra_dependencies: Vec<String>,
    autoplan: Option<bool>,
    skip: Option<bool>,
    terraform_version: String,
    terraform_distribution: String,
    marked_project: Option<bool>,
}

type Memo<T> = Arc<OnceLock<Res<T>>>;

struct State {
    opts: Opts,
    dependencies: DashMap<String, Memo<Option<Arc<Vec<String>>>>>,
    locals: DashMap<(String, String), Memo<ResolvedLocals>>,
    /// For each project directory (relative to the root), the configs its
    /// `dependency` blocks point at, relative to it. Ordering follows these
    /// even when `--ignore-dependency-blocks` keeps them out of
    /// `when_modified`.
    dep_edges: DashMap<String, Vec<String>>,
}

static NAME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9_-]+").unwrap());

thread_local! {
    /// Configs whose dependencies this thread is in the middle of computing.
    static IN_PROGRESS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn unique(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for i in items {
        if seen.insert(i.clone()) {
            out.push(i);
        }
    }
    out
}

fn resolve_locals(locals: &BTreeMap<String, Value>) -> Res<ResolvedLocals> {
    let mut r = ResolvedLocals::default();
    let as_string = |key: &str, v: &Value| -> Res<String> {
        v.as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("{key} must be a string, got {}", v.type_name()))
    };
    let as_bool = |key: &str, v: &Value| -> Res<bool> {
        match v {
            Value::Bool(b) => Ok(*b),
            other => Err(format!("{key} must be a bool, got {}", other.type_name())),
        }
    };
    if let Some(v) = locals.get("atlantis_workflow") {
        r.workflow = as_string("atlantis_workflow", v)?;
    }
    if let Some(v) = locals.get("atlantis_terraform_version") {
        r.terraform_version = as_string("atlantis_terraform_version", v)?;
    }
    if let Some(v) = locals.get("atlantis_terraform_distribution") {
        r.terraform_distribution = as_string("atlantis_terraform_distribution", v)?;
    }
    if let Some(v) = locals.get("atlantis_autoplan") {
        r.autoplan = Some(as_bool("atlantis_autoplan", v)?);
    }
    if let Some(v) = locals.get("atlantis_skip") {
        r.skip = Some(as_bool("atlantis_skip", v)?);
    }
    if let Some(v) = locals.get("atlantis_apply_requirements") {
        let mut reqs = Vec::new();
        for item in v
            .as_list()
            .map_err(|e| format!("atlantis_apply_requirements: {e}"))?
        {
            reqs.push(as_string("atlantis_apply_requirements", item)?);
        }
        r.apply_requirements = Some(reqs);
    }
    if let Some(v) = locals.get("atlantis_project") {
        r.marked_project = Some(as_bool("atlantis_project", v)?);
    }
    if let Some(v) = locals.get("extra_atlantis_dependencies") {
        let items = v
            .as_list()
            .map_err(|e| format!("extra_atlantis_dependencies: {e}"))?;
        for (pos, item) in items.iter().enumerate() {
            match item {
                Value::Str(s) => r.extra_dependencies.push(s.to_string()),
                _ => {
                    return Err(crate::value::fatal(format!(
                        "extra_atlantis_dependencies contains non-string value at position {pos}"
                    )));
                }
            }
        }
    }
    Ok(r)
}

fn merge_resolved(mut parent: ResolvedLocals, child: ResolvedLocals) -> ResolvedLocals {
    if !child.workflow.is_empty() {
        parent.workflow = child.workflow;
    }
    if !child.terraform_version.is_empty() {
        parent.terraform_version = child.terraform_version;
    }
    if !child.terraform_distribution.is_empty() {
        parent.terraform_distribution = child.terraform_distribution;
    }
    if child.autoplan.is_some() {
        parent.autoplan = child.autoplan;
    }
    if child.skip.is_some() {
        parent.skip = child.skip;
    }
    if child.marked_project.is_some() {
        parent.marked_project = child.marked_project;
    }
    if child.apply_requirements.is_some() {
        parent.apply_requirements = child.apply_requirements;
    }
    parent.extra_dependencies.extend(child.extra_dependencies);
    parent
}

/// The terraform version for a project: its `atlantis_terraform_version`
/// local, else the nearest `.terraform-version` file between its directory
/// and the repository root, else the `--terraform-version` default.
pub(crate) fn resolve_terraform_version(o: &Opts, local: &str, project_dir: &str) -> String {
    if !local.is_empty() {
        return local.to_string();
    }
    let root = paths::clean(&o.git_root);
    let mut dir = paths::abs(project_dir);
    loop {
        if let Ok(raw) = std::fs::read_to_string(paths::join2(&dir, ".terraform-version")) {
            let v = raw.trim();
            if !v.is_empty() {
                return v.to_string();
            }
        }
        if dir == root || !dir.starts_with(&format!("{root}/")) {
            break;
        }
        dir = paths::dir(&dir);
    }
    o.default_terraform_version.clone()
}

/// The name and the workspace of a project, when asked for: its directory
/// with everything but letters, digits, `_` and `-` replaced.
pub(crate) fn project_names(o: &Opts, project: &mut Project) {
    let name = NAME_RE.replace_all(&project.dir, "_").into_owned();
    if o.create_project_name {
        project.name = name.clone();
    }
    if o.create_workspace {
        project.workspace = name;
    }
}

impl State {
    fn resolve_terraform_version(&self, local: &str, project_dir: &str) -> String {
        resolve_terraform_version(&self.opts, local, project_dir)
    }

    /// `makePathAbsolute`
    fn make_path_absolute(&self, path: &str, parent_path: &str) -> String {
        if path.starts_with(&self.opts.git_root) {
            return path.to_string();
        }
        paths::join2(&paths::dir(parent_path), path)
    }

    /// `parseLocals`: the Atlantis-related locals of `file_path`, merged over
    /// those of the configs it includes.
    fn parse_locals(&self, file_path: &str, ctx_path: &str) -> Res<ResolvedLocals> {
        let key = (file_path.to_string(), ctx_path.to_string());
        let cell = match self.locals.get(&key) {
            Some(c) => c.clone(),
            None => self.locals.entry(key).or_default().clone(),
        };
        cell.get_or_init(|| {
            let eng = engine();
            let ctx = Ctx::leaf(ctx_path);
            let file = eng.file(file_path)?;
            let base = tg::eval_base(eng, &file, &ctx, None)?;
            let mut merged = ResolvedLocals::default();
            for inc in &base.includes {
                // Errors in an included config are ignored here, as in the
                // original; they surface through the dependency parse.
                let parent = (|| -> Res<ResolvedLocals> {
                    let parent_file = eng.file(&paths::abs(&inc.path))?;
                    let parent_base = tg::eval_base(eng, &parent_file, &ctx, Some(inc))?;
                    resolve_locals(&parent_base.locals)
                })()
                .unwrap_or_default();
                merged = merge_resolved(merged, parent);
            }
            let child = resolve_locals(&base.locals)?;
            Ok(merge_resolved(merged, child))
        })
        .clone()
    }

    /// `getDependencies`: every path that should trigger a plan of the
    /// config at `path`. `None` means "this is not a project".
    ///
    /// An included config is cascaded into like any other dependency. (The
    /// original used to mark included paths as "not a project" in the cache
    /// its goroutines share, which made the result depend on timing; it no
    /// longer does.)
    fn get_dependencies(&self, path: &str) -> Res<Option<Arc<Vec<String>>>> {
        let cell = match self.dependencies.get(path) {
            Some(c) => c.clone(),
            None => self
                .dependencies
                .entry(path.to_string())
                .or_default()
                .clone(),
        };
        if let Some(done) = cell.get() {
            return done.clone();
        }
        // Never wait for another thread here. Configs can refer to each
        // other (or to themselves) in a cycle, and waiting on an in-flight
        // computation is how the original deadlocks. Two threads may compute
        // the same entry; the results are identical and the first one wins.
        let reentered = IN_PROGRESS.with(|s| s.borrow().iter().any(|p| p == path));
        if reentered {
            return Err(format!("dependency cycle through {path}"));
        }
        IN_PROGRESS.with(|s| s.borrow_mut().push(path.to_string()));
        let result = self.compute_dependencies(path);
        IN_PROGRESS.with(|s| {
            s.borrow_mut().pop();
        });
        let _ = cell.set(result);
        cell.get().expect("just set").clone()
    }

    fn compute_dependencies(&self, path: &str) -> Res<Option<Arc<Vec<String>>>> {
        // Globs and other non-config paths reach here through cascading;
        // they can never be read as a config.
        if path.contains('*') {
            return Err(format!("open {path}: no such file or directory"));
        }
        let eng = engine();
        let o = &self.opts;
        let ctx = Ctx::leaf(path);
        let file = eng.file(path)?;

        // parseModule
        let includes = tg::eval_includes(eng, &file, &ctx)?;
        let is_parent = includes.is_empty() && !tg::has_plain_terraform_source(eng, &file, &ctx);
        if is_parent && o.ignore_parent_terragrunt {
            return Ok(None);
        }

        let mut dependencies: Vec<String> = Vec::new();
        for inc in &includes {
            dependencies.push(inc.path.clone());
        }

        let parsed = tg::partial_parse(eng, &file, &ctx, None)?;
        let locals = self.parse_locals(path, path)?;

        for dep in &locals.extra_dependencies {
            if !dependencies.contains(dep) {
                dependencies.push(dep.clone());
            }
        }

        if let Some(paths_list) = &parsed.dependencies {
            let dep_files: Vec<String> = paths_list
                .iter()
                .map(|p| paths::join2(p, "terragrunt.hcl"))
                .collect();
            self.record_dep_edges(path, &dep_files);
            if !o.ignore_dependency_blocks {
                dependencies.extend(dep_files);
            }
        }

        if let Some(tf) = &parsed.terraform {
            if let Some(source) = &tf.source
                && let Some(local) = detect_local_source(source, &paths::dir(path))?
            {
                dependencies.push(paths::join2(&local, "*.tf*"));
                dependencies.extend(tfmod::local_module_globs(&paths::clean(&local))?);
            }
            for arg in &tf.extra_args {
                if let Some(files) = &arg.required_var_files {
                    dependencies.extend(files.iter().cloned());
                }
                if let Some(files) = &arg.optional_var_files {
                    dependencies.extend(files.iter().cloned());
                }
                if let Some(args) = &arg.arguments {
                    for flag in args {
                        if let Some(f) = flag.strip_prefix("-var-file=") {
                            dependencies.push(f.to_string());
                        }
                    }
                }
            }
        }

        let non_empty: Vec<String> = dependencies
            .into_iter()
            .filter(|d| !d.is_empty())
            .map(|d| {
                if paths::is_abs(&d) {
                    d
                } else {
                    self.make_path_absolute(&d, path)
                }
            })
            .collect();

        let mut cascaded: Vec<String> = Vec::new();
        for dep in &non_empty {
            cascaded.push(dep.clone());
            if !o.cascade_dependencies {
                continue;
            }
            let Ok(Some(child_deps)) = self.get_dependencies(dep) else {
                continue;
            };
            for child in child_deps.iter() {
                let abs = if paths::is_abs(child) {
                    child.clone()
                } else {
                    paths::abs(&paths::join(&[dep, "..", child]))
                };
                if !cascaded.contains(&abs) {
                    cascaded.push(abs);
                }
            }
        }

        if paths::base(path) == "terragrunt.hcl" {
            cascaded.extend(tfmod::local_module_globs(&paths::dir(path))?);
        }

        Ok(Some(Arc::new(cascaded)))
    }

    /// `recordDepBlockEdges`
    fn record_dep_edges(&self, config_path: &str, dep_files: &[String]) {
        if dep_files.is_empty() {
            return;
        }
        let project_dir = paths::dir(config_path);
        let Ok(key) = paths::rel(&self.opts.git_root, &project_dir) else {
            return;
        };
        let mut edges = self.dep_edges.entry(key).or_default();
        for dep in dep_files {
            let abs = if paths::is_abs(dep) {
                dep.clone()
            } else {
                self.make_path_absolute(dep, config_path)
            };
            if let Ok(rel) = paths::rel(&project_dir, &abs)
                && !edges.contains(&rel)
            {
                edges.push(rel);
            }
        }
    }

    fn project_names(&self, project: &mut Project) {
        project_names(&self.opts, project);
    }

    /// `createProject`
    fn create_project(&self, source_path: &str) -> Res<Option<Project>> {
        let o = &self.opts;
        let Some(dependencies) = self.get_dependencies(source_path)? else {
            return Ok(None);
        };

        let absolute_source_dir = format!("{}/", paths::dir(source_path));
        let locals = self.parse_locals(source_path, source_path)?;
        if locals.skip == Some(true) {
            return Ok(None);
        }

        let mut relative: Vec<String> = vec!["*.hcl".into(), "*.tf*".into()];
        for dep in dependencies.iter() {
            let absolute = if paths::is_abs(dep) {
                dep.clone()
            } else {
                self.make_path_absolute(dep, source_path)
            };
            relative.push(paths::rel(&absolute_source_dir, &absolute)?);
        }

        let mut relative_source_dir = absolute_source_dir
            .strip_prefix(o.git_root.as_str())
            .unwrap_or(&absolute_source_dir)
            .to_string();
        if let Some(s) = relative_source_dir.strip_suffix('/') {
            relative_source_dir = s.to_string();
        }
        if relative_source_dir.is_empty() {
            relative_source_dir = ".".into();
        }

        let mut project = Project {
            dir: relative_source_dir,
            workflow: if locals.workflow.is_empty() {
                o.default_workflow.clone()
            } else {
                locals.workflow
            },
            terraform_version: self
                .resolve_terraform_version(&locals.terraform_version, &paths::dir(source_path)),
            terraform_distribution: if locals.terraform_distribution.is_empty() {
                o.default_terraform_distribution.clone()
            } else {
                locals.terraform_distribution
            },
            apply_requirements: locals.apply_requirements.or_else(|| {
                if o.default_apply_requirements.is_empty() {
                    None
                } else {
                    Some(o.default_apply_requirements.clone())
                }
            }),
            autoplan_enabled: locals.autoplan.unwrap_or(o.autoplan),
            when_modified: Some(unique(relative)),
            ..Default::default()
        };
        self.project_names(&mut project);
        Ok(Some(project))
    }

    /// `createHclProject`
    fn create_hcl_project(
        &self,
        source_paths: &[String],
        working_dir: &str,
        project_hcl: &str,
    ) -> Res<Option<Project>> {
        let o = &self.opts;
        let project_hcl_file = paths::join2(working_dir, project_hcl);
        let locals = self.parse_locals(&project_hcl_file, working_dir)?;
        if locals.skip == Some(true) {
            return Ok(None);
        }
        if o.use_project_markers && locals.marked_project != Some(true) {
            return Ok(None);
        }

        let mut project_hcl_dependencies = Vec::new();
        for dep in &locals.extra_dependencies {
            project_hcl_dependencies.push(paths::rel(working_dir, dep)?);
        }

        let mut child_dependencies: Vec<String> = Vec::new();
        for source_path in source_paths {
            let Some(dependencies) = self.get_dependencies(source_path)? else {
                return Ok(None);
            };
            let mut relative: Vec<String> = vec![
                "*.hcl".into(),
                "*.tf*".into(),
                "**/*.hcl".into(),
                "**/*.tf*".into(),
            ];
            for dep in dependencies.iter() {
                let absolute = if paths::is_abs(dep) {
                    dep.clone()
                } else {
                    self.make_path_absolute(dep, source_path)
                };
                let rel = paths::rel(working_dir, &absolute)?;
                if !absolute.contains(working_dir) {
                    relative.push(rel);
                }
            }
            child_dependencies.extend(relative);
        }

        let dir = paths::rel(&o.git_root, working_dir)?;
        child_dependencies.extend(project_hcl_dependencies);
        let mut project = Project {
            dir,
            workflow: if locals.workflow.is_empty() {
                o.default_workflow.clone()
            } else {
                locals.workflow
            },
            terraform_version: self
                .resolve_terraform_version(&locals.terraform_version, working_dir),
            terraform_distribution: if locals.terraform_distribution.is_empty() {
                o.default_terraform_distribution.clone()
            } else {
                locals.terraform_distribution
            },
            apply_requirements: locals.apply_requirements.or_else(|| {
                if o.default_apply_requirements.is_empty() {
                    None
                } else {
                    Some(o.default_apply_requirements.clone())
                }
            }),
            autoplan_enabled: locals.autoplan.unwrap_or(o.autoplan),
            when_modified: Some(unique(child_dependencies)),
            ..Default::default()
        };
        self.project_names(&mut project);
        Ok(Some(project))
    }
}

// ---------------------------------------------------------------------------
// Module source detection (go-getter's `Detect`)
// ---------------------------------------------------------------------------

static FORCED_GETTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z0-9]+)::(.+)$").unwrap());
static SSH_LIKE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:([^@]+)@)?([^:]+):/?(.+)$").unwrap());

/// Whether Go's `url.Parse` would find a scheme in `raw`.
fn has_url_scheme(raw: &str) -> bool {
    for (i, c) in raw.chars().enumerate() {
        match c {
            'a'..='z' | 'A'..='Z' => {}
            '0'..='9' | '+' | '-' | '.' => {
                if i == 0 {
                    return false;
                }
            }
            ':' => return i > 0,
            _ => return false,
        }
    }
    false
}

/// `getter.SourceDirSubdir`
fn source_dir_subdir(src: &str) -> (String, String) {
    let stop = src.find('?').unwrap_or(src.len());
    let offset = src[..stop].find("://").map(|i| i + 3).unwrap_or(0);
    let Some(idx) = src[offset..stop].find("//") else {
        return (src.to_string(), String::new());
    };
    let idx = idx + offset;
    let mut subdir = src[idx + 2..].to_string();
    let mut base = src[..idx].to_string();
    if let Some(q) = subdir.find('?') {
        base.push_str(&subdir[q..]);
        subdir.truncate(q);
    }
    (base, subdir)
}

/// If the terraform `source` points at the local filesystem, returns the
/// path the original tool derives from it (which may contain `//`).
pub fn detect_local_source(source: &str, pwd: &str) -> Res<Option<String>> {
    let (forced, rest) = match FORCED_GETTER.captures(source) {
        Some(c) => (Some(c[1].to_string()), c[2].to_string()),
        None => (None, source.to_string()),
    };
    let (get_src, sub_dir) = source_dir_subdir(&rest);
    if has_url_scheme(&get_src) {
        // Returned untouched, so only an explicit file:// URL is local.
        return Ok(source.strip_prefix("file://").map(str::to_string));
    }
    if get_src.starts_with("github.com/")
        || get_src.starts_with("gitlab.com/")
        || get_src.starts_with("bitbucket.org/")
        || get_src.contains(".amazonaws.com/")
        || get_src.contains("googleapis.com/")
    {
        return Ok(None);
    }
    if get_src.contains(':') && SSH_LIKE.is_match(&get_src) {
        return Ok(None);
    }
    if get_src.is_empty() {
        return Err(format!("invalid source string: {source}"));
    }
    let mut full = get_src.clone();
    if !paths::is_abs(&full) {
        let mut base = pwd.to_string();
        if let Ok(meta) = std::fs::symlink_metadata(pwd)
            && meta.file_type().is_symlink()
            && let Ok(real) = std::fs::canonicalize(pwd)
        {
            base = real.to_string_lossy().into_owned();
        }
        full = paths::join2(&base, &full);
    }
    if forced.is_some() {
        return Ok(None);
    }
    if !sub_dir.is_empty() {
        full = format!("{full}//{sub_dir}");
    }
    Ok(Some(full))
}

// ---------------------------------------------------------------------------
// File discovery
// ---------------------------------------------------------------------------

fn walk(
    dir: &str,
    module_dir_ok: bool,
    extra_name: &str,
    skip_stack_dirs: bool,
    root_hcl: &mut Vec<String>,
    configs: &mut Vec<String>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // kind: 0 = regular file, 1 = directory, 2 = symlink or other.
    let mut names: Vec<(String, u8)> = entries
        .filter_map(|e| e.ok())
        .map(|e| {
            let kind = match e.file_type() {
                Ok(t) if t.is_dir() => 1,
                Ok(t) if t.is_file() => 0,
                _ => 2,
            };
            (e.file_name().to_string_lossy().into_owned(), kind)
        })
        .collect();
    names.sort();
    // The original checks with stat, so a symlink to a file counts.
    let exists_as_file = |n: &str| -> bool {
        match names.iter().find(|(name, _)| name == n) {
            Some((_, 0)) => true,
            Some((_, 2)) => std::fs::metadata(paths::join2(dir, n))
                .map(|m| !m.is_dir())
                .unwrap_or(false),
            _ => false,
        }
    };
    if exists_as_file("root.hcl") {
        root_hcl.push(paths::join2(dir, "root.hcl"));
    }
    if module_dir_ok {
        for candidate in ["terragrunt.hcl.json", "terragrunt.hcl", extra_name] {
            if !candidate.is_empty() && exists_as_file(candidate) {
                configs.push(paths::join2(dir, candidate));
                break;
            }
        }
    }
    for (name, kind) in &names {
        if *kind != 1 || is_cache_dir(name) || (skip_stack_dirs && name == STACK_OUTPUT_DIR) {
            continue;
        }
        walk(
            &paths::join2(dir, name),
            module_dir_ok,
            extra_name,
            skip_stack_dirs,
            root_hcl,
            configs,
        );
    }
}

/// Terragrunt's download cache and Terraform's data directory. Terragrunt
/// never looks for configs in them. The original tool still walks them in
/// search of `root.hcl` files, which costs far more than everything else it
/// does on a checkout that has been planned, and can only ever find copies
/// of files that live elsewhere in the repository. This port skips them.
fn is_cache_dir(name: &str) -> bool {
    name == ".terragrunt-cache" || name == ".terraform"
}

/// Where `terragrunt stack generate` writes the units of a stack.
const STACK_OUTPUT_DIR: &str = ".terragrunt-stack";

/// `FindConfigFilesInPath`: `root.hcl` files anywhere under `root_path`,
/// followed by the terragrunt configs terragrunt itself would discover.
/// With stacks enabled, generated units are left out.
fn find_config_files(
    root_path: &str,
    config_path_base: &str,
    skip_stack_dirs: bool,
) -> Vec<String> {
    let mut root_hcl = Vec::new();
    let mut configs = Vec::new();
    let is_dir = std::fs::metadata(root_path)
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if is_dir && !paths::clean(root_path).split('/').any(is_cache_dir) {
        walk(
            root_path,
            true,
            config_path_base,
            skip_stack_dirs,
            &mut root_hcl,
            &mut configs,
        );
    }
    if skip_stack_dirs {
        // The original tests the two lists differently when the search
        // itself starts in a generated directory.
        let inside = format!("/{STACK_OUTPUT_DIR}/");
        if paths::base(root_path) == STACK_OUTPUT_DIR || root_path.contains(&inside) {
            root_hcl.clear();
        }
        configs.retain(|c| !c.contains(&inside));
    }
    root_hcl.extend(configs);
    root_hcl
}

/// `getAllTerragruntFiles`
fn get_all_terragrunt_files(o: &Opts, path: &str) -> Res<Vec<String>> {
    let mut working_paths = vec![path.to_string()];
    if !o.filter_paths.is_empty() && o.project_hcl_files.is_empty() {
        working_paths.clear();
        for filter in &o.filter_paths {
            let matched = go_glob(filter)?;
            // A filter that matches nothing is an error, not an empty
            // config: a typo should not look like a healthy run.
            if matched.is_empty() {
                if !o.allow_unmatched_filters {
                    return Err(format!("--filter {filter:?} matched no directories"));
                }
                // A branch cut before a filtered directory existed is a
                // healthy checkout, and its other filters still apply.
                warn(&format!(
                    "--filter {filter:?} matched no directories; ignored because of --allow-unmatched-filters"
                ));
            }
            working_paths.extend(matched);
        }
    }
    let extra = paths::base(path);
    let found: Vec<Vec<String>> = working_paths
        .par_iter()
        .map(|wp| find_config_files(wp, &extra, o.enable_stacks))
        .collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in found.into_iter().flatten() {
        if seen.insert(p.clone()) {
            out.push(paths::abs(&p));
        }
    }
    Ok(out)
}

/// `filepath.Glob`: a pattern without metacharacters matches itself when
/// it exists, keeping its spelling.
///
/// This follows Go's algorithm step by step, because its edge cases decide
/// which directories a `--filter` selects: the pattern is split into a
/// directory part and a final element, the directory part is expanded
/// first, and the final element is matched against the names in each
/// resulting directory. A pattern such as `live/*/` therefore matches
/// nothing, since its final element is empty.
fn go_glob(pattern: &str) -> Res<Vec<String>> {
    let has_meta = |s: &str| s.contains(['*', '?', '[', '\\']);
    if !has_meta(pattern) {
        return Ok(if std::fs::symlink_metadata(pattern).is_ok() {
            vec![pattern.to_string()]
        } else {
            vec![]
        });
    }
    let (dir, file) = match pattern.rfind('/') {
        Some(i) => (&pattern[..=i], &pattern[i + 1..]),
        None => ("", pattern),
    };
    let dir = match dir {
        "" => ".",
        "/" => "/",
        d => &d[..d.len() - 1],
    };
    let matcher = glob::Pattern::new(file).map_err(|e| format!("syntax error in pattern: {e}"))?;
    let mut out = Vec::new();
    let mut match_in = |d: &str| {
        if !std::fs::metadata(d).map(|m| m.is_dir()).unwrap_or(false) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(d) else {
            return;
        };
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for n in names {
            if matcher.matches(&n) {
                out.push(paths::join2(d, &n));
            }
        }
    };
    if !has_meta(dir) {
        match_in(dir);
    } else {
        if dir == pattern {
            return Err("syntax error in pattern".into());
        }
        for d in go_glob(dir)? {
            match_in(&d);
        }
    }
    Ok(out)
}

/// `getAllTerragruntProjectHclFiles`
fn get_all_project_hcl_dirs(o: &Opts) -> HashMap<String, Vec<String>> {
    fn visit(dir: &str, target: &str, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut names: Vec<(String, bool)> = entries
            .filter_map(|e| e.ok())
            .map(|e| {
                let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                (e.file_name().to_string_lossy().into_owned(), is_dir)
            })
            .collect();
        names.sort();
        for (name, is_dir) in &names {
            if *is_dir {
                visit(&paths::join2(dir, name), target, out);
            } else if name == target {
                out.push(paths::abs(dir));
            }
        }
    }
    let mut map = HashMap::new();
    for name in &o.project_hcl_files {
        let mut dirs = Vec::new();
        visit(&o.git_root, name, &mut dirs);
        map.insert(name.clone(), dirs);
    }
    map
}

// ---------------------------------------------------------------------------
// Old config and output
// ---------------------------------------------------------------------------

struct OldConfig {
    projects: Vec<Project>,
    workflows: Option<Y>,
    /// The file as it was, to carry sections over verbatim.
    raw: String,
}

fn y_str(y: Option<&Y>, field: &str) -> Res<String> {
    match y {
        None | Some(Y::Null) => Ok(String::new()),
        Some(Y::Str(s)) => Ok(s.clone()),
        Some(_) => Err(format!("cannot unmarshal {field} into a string")),
    }
}

fn y_bool(y: Option<&Y>, field: &str) -> Res<bool> {
    match y {
        None | Some(Y::Null) => Ok(false),
        Some(Y::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("cannot unmarshal {field} into a bool")),
    }
}

fn y_str_list(y: Option<&Y>, field: &str) -> Res<Option<Vec<String>>> {
    match y {
        None | Some(Y::Null) => Ok(None),
        Some(Y::Seq(items)) => items
            .iter()
            .map(|i| y_str(Some(i), field))
            .collect::<Res<Vec<_>>>()
            .map(Some),
        Some(_) => Err(format!("cannot unmarshal {field} into a list")),
    }
}

fn read_old_config(output_path: &str) -> Res<Option<OldConfig>> {
    let Ok(text) = std::fs::read_to_string(output_path) else {
        return Ok(None);
    };
    let doc = yaml::parse(&text)?;
    let mut projects = Vec::new();
    match doc.get("projects") {
        None | Some(Y::Null) => {}
        Some(Y::Seq(items)) => {
            for p in items {
                let autoplan = p.get("autoplan");
                projects.push(Project {
                    dir: y_str(p.get("dir"), "dir")?,
                    workflow: y_str(p.get("workflow"), "workflow")?,
                    workspace: y_str(p.get("workspace"), "workspace")?,
                    name: y_str(p.get("name"), "name")?,
                    autoplan_enabled: y_bool(autoplan.and_then(|a| a.get("enabled")), "enabled")?,
                    when_modified: y_str_list(
                        autoplan.and_then(|a| a.get("when_modified")),
                        "when_modified",
                    )?,
                    terraform_version: y_str(p.get("terraform_version"), "terraform_version")?,
                    terraform_distribution: y_str(
                        p.get("terraform_distribution"),
                        "terraform_distribution",
                    )?,
                    apply_requirements: y_str_list(
                        p.get("apply_requirements"),
                        "apply_requirements",
                    )?,
                    execution_order_group: match p.get("execution_order_group") {
                        Some(Y::Int(i)) => Some(*i),
                        _ => None,
                    },
                    depends_on: y_str_list(p.get("depends_on"), "depends_on")?.unwrap_or_default(),
                });
            }
        }
        Some(_) => return Err("cannot unmarshal projects into a list".into()),
    }
    let workflows = match doc.get("workflows") {
        None | Some(Y::Null) => None,
        Some(w) => Some(w.clone()),
    };
    Ok(Some(OldConfig {
        projects,
        workflows,
        raw: text,
    }))
}

fn str_seq(items: &[String]) -> Y {
    Y::Seq(items.iter().map(|s| Y::Str(s.clone())).collect())
}

fn project_yaml(p: &Project) -> Y {
    let mut m: Vec<(String, Y)> = Vec::new();
    if let Some(reqs) = &p.apply_requirements {
        m.push(("apply_requirements".into(), str_seq(reqs)));
    }
    m.push((
        "autoplan".into(),
        Y::Map(vec![
            ("enabled".into(), Y::Bool(p.autoplan_enabled)),
            (
                "when_modified".into(),
                match &p.when_modified {
                    Some(list) => str_seq(list),
                    None => Y::Null,
                },
            ),
        ]),
    ));
    if !p.depends_on.is_empty() {
        m.push(("depends_on".into(), str_seq(&p.depends_on)));
    }
    m.push(("dir".into(), Y::Str(p.dir.clone())));
    if let Some(g) = p.execution_order_group {
        m.push(("execution_order_group".into(), Y::Int(g)));
    }
    for (key, val) in [
        ("name", &p.name),
        ("terraform_distribution", &p.terraform_distribution),
        ("terraform_version", &p.terraform_version),
        ("workflow", &p.workflow),
        ("workspace", &p.workspace),
    ] {
        if !val.is_empty() {
            m.push((key.into(), Y::Str(val.clone())));
        }
    }
    Y::Map(m)
}

/// `--filter-git`: files changed between `git_ref` and HEAD, plus
/// uncommitted changes, as paths relative to `root`.
fn git_changed_files(root: &str, git_ref: &str) -> Res<Vec<String>> {
    let git = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let real = |p: &str| {
        std::fs::canonicalize(p)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string())
    };
    let repo_root =
        git(&["rev-parse", "--show-toplevel"]).ok_or_else(|| "git rev-parse failed".to_string())?;
    let rel_inside = paths::rel(&real(repo_root.trim()), &real(root))?;
    let committed = format!("{git_ref}...HEAD");
    let mut files: Vec<String> = Vec::new();
    let mut failed = false;
    for args in [
        ["diff", "--name-only", committed.as_str()],
        ["diff", "--name-only", git_ref],
    ] {
        let Some(out) = git(&args) else {
            failed = true;
            continue;
        };
        for line in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if let Ok(rel) = paths::rel(&rel_inside, line)
                && !rel.starts_with("..")
                && !files.contains(&rel)
            {
                files.push(rel);
            }
        }
    }
    if failed && files.is_empty() {
        return Err(format!("git diff failed for ref {git_ref:?}"));
    }
    Ok(files)
}

/// Whether any changed file matches one of the project's autoplan patterns.
fn project_touched_by(project: &Project, changed: &[String]) -> bool {
    let Some(watched) = &project.when_modified else {
        return false;
    };
    changed.iter().any(|file| {
        let parts: Vec<&str> = file.split('/').collect();
        watched.iter().any(|w| {
            let pattern = paths::clean(&paths::join2(&project.dir, w));
            let segs: Vec<&str> = pattern.split('/').collect();
            match_segments(&segs, &parts)
        })
    })
}

pub(crate) fn warn(msg: &str) {
    eprintln!("level=warning msg={:?}", msg);
}

/// `--exclude` patterns as paths relative to the repository root. A pattern
/// given as an absolute path, or starting with `.`, is resolved against the
/// current directory first.
pub(crate) fn normalize_filter_paths(filters: &[String], root: &str) -> Vec<String> {
    let abs_root = paths::abs(root);
    filters
        .iter()
        .map(|f| {
            if (paths::is_abs(f) || f.starts_with('.'))
                && let Ok(rel) = paths::rel(&abs_root, &paths::abs(f))
                && !rel.starts_with("..")
            {
                return rel;
            }
            f.clone()
        })
        .collect()
}

/// Whether `pattern` selects the directory `path` or one of its ancestors.
/// A plain path selects itself and everything beneath it; a glob (`*`, `?`,
/// `[...]`, and `**` for any number of segments) is tried at every level.
pub(crate) fn dir_glob_matches(pattern: &str, path: &str) -> bool {
    // Backslashes are separators too, whatever system wrote the pattern.
    let (pattern, path) = (pattern.replace('\\', "/"), path.replace('\\', "/"));
    let (pattern, path) = (pattern.as_str(), path.as_str());
    let pattern = pattern.strip_suffix('/').unwrap_or(pattern);
    if !pattern.contains(['*', '?', '[', '\\']) {
        return path == pattern || path.starts_with(&format!("{pattern}/"));
    }
    let segs: Vec<&str> = pattern.split('/').collect();
    let mut d = path;
    loop {
        let parts: Vec<&str> = d.split('/').collect();
        if match_segments(&segs, &parts) {
            return true;
        }
        match d.rfind('/') {
            Some(idx) if idx > 0 => d = &d[..idx],
            _ => return false,
        }
    }
}

fn match_segments(pattern: &[&str], name: &[&str]) -> bool {
    let Some((head, tail)) = pattern.split_first() else {
        return name.is_empty();
    };
    if *head == "**" {
        return match_segments(tail, name)
            || (!name.is_empty() && match_segments(pattern, &name[1..]));
    }
    let Some((first, rest)) = name.split_first() else {
        return false;
    };
    // A malformed pattern matches nothing.
    paths::glob_match(head, first) == Some(true) && match_segments(tail, rest)
}

/// Runs the generator and returns the YAML document and the number of
/// projects in it.
pub fn run(mut o: Opts) -> Res<(String, usize)> {
    o.git_root = format!("{}/", paths::abs(&o.git_root));
    tg::allow_command_execution(o.allow_config_command_execution);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(o.num_executors.max(1))
        .stack_size(16 * 1024 * 1024)
        .build()
        .map_err(|e| format!("failed to start worker threads: {e}"))?;
    pool.install(|| run_inner(o))
}

fn run_inner(o: Opts) -> Res<(String, usize)> {
    let git_root = o.git_root.clone();
    let mut working_dirs = vec![git_root.clone()];
    let mut project_hcl_dir_map: HashMap<String, Vec<String>> = HashMap::new();
    let mut project_hcl_dirs: Vec<String> = Vec::new();
    if !o.project_hcl_files.is_empty() {
        working_dirs.clear();
        project_hcl_dir_map = get_all_project_hcl_dirs(&o);
        for name in &o.project_hcl_files {
            let dirs = project_hcl_dir_map.get(name).cloned().unwrap_or_default();
            project_hcl_dirs.extend(dirs.iter().cloned());
            working_dirs.extend(dirs);
        }
        if o.create_hcl_project_external_childs {
            working_dirs.push(git_root.clone());
        }
    }

    let old = read_old_config(&o.output_path)?;
    let mut projects: Vec<Project> = Vec::new();
    let mut workflows: Option<Y> = None;
    let mut old_raw = String::new();
    if let Some(old) = old {
        if o.preserve_workflows {
            workflows = old.workflows;
        }
        if o.preserve_projects {
            projects = old.projects;
        }
        old_raw = old.raw;
    }

    // Which engine `--engine` comes to is decided here, after the old
    // config is read, as in the original: `auto` asks the terragrunt binary
    // for its version.
    let engine = engine_cli::resolve_engine(&o.engine);
    if engine == Engine::Library {
        warn(
            "deprecated: the embedded terragrunt library engine (--engine=library) is frozen at terragrunt v0.99.x and will be removed in v1.27 of terragrunt-atlantis-config. Migrate to the CLI engine: upgrade terragrunt to v1.x (or run --engine=cli with a v1.x binary on PATH); --engine=auto does this automatically once terragrunt v1+ is installed.",
        );
        if o.allow_config_command_execution {
            warn(config_guard::ALLOW_WARNING);
        }
    }
    if o.enable_stacks {
        warn(
            "deprecated: --enable-stacks will be removed in v1.27 of terragrunt-atlantis-config, together with the library engine. With terragrunt v1.x the CLI engine handles stacks natively (a terragrunt.stack.hcl owns its whole directory subtree); run with --engine=cli and a terragrunt v1+ binary to be ready.",
        );
    }
    if engine == Engine::Cli {
        // The cli engine has the terragrunt binary find the projects. What
        // is done with them afterwards is shared with the library engine.
        for project in engine_cli::generate_projects(&o)? {
            let existing = if o.preserve_projects {
                projects.iter().position(|p| p.dir == project.dir)
            } else {
                None
            };
            match existing {
                Some(i) => projects[i] = project,
                None => projects.push(project),
            }
        }
        working_dirs.clear();
    }

    let mut failed = 0usize;
    let state = State {
        opts: o.clone(),
        dependencies: DashMap::new(),
        locals: DashMap::new(),
        dep_edges: DashMap::new(),
    };

    // Stacks are found first: they decide which configs get no project of
    // their own.
    let mut stack_manager: Option<stacks::Manager> = None;
    if o.enable_stacks && engine == Engine::Library {
        let definition_file =
            if o.stack_definition_file.is_empty() || paths::is_abs(&o.stack_definition_file) {
                o.stack_definition_file.clone()
            } else {
                paths::join2(&git_root, &o.stack_definition_file)
            };
        let mut manager = stacks::Manager::new(stacks::Settings {
            git_root: git_root.clone(),
            definition_file,
            stack_workflow: o.stack_workflow.clone(),
            default_workflow: o.default_workflow.clone(),
            create_project_name: o.create_project_name,
            create_workspace: o.create_workspace,
            autoplan: o.autoplan,
            default_terraform_distribution: o.default_terraform_distribution.clone(),
            cascade_dependencies: o.cascade_dependencies,
        });
        let cascade = |config: &str| state.get_dependencies(config).ok().flatten();
        match manager.discover(&cascade) {
            Err(e) => warn(&format!("Failed to discover stacks: {e}")),
            Ok(0) => {}
            Ok(_) => {
                if let Ok(files) = get_all_terragrunt_files(&o, &git_root) {
                    let modules: Vec<String> = files
                        .iter()
                        .filter_map(|f| paths::rel(&git_root, f).ok())
                        .collect();
                    manager.assign_modules(&modules);
                }
            }
        }
        stack_manager = Some(manager);
    }
    let stack_owned = |config: &str| -> bool {
        stack_manager
            .as_ref()
            .is_some_and(|m| paths::rel(&git_root, config).is_ok_and(|rel| m.owns(&rel)))
    };

    for working_dir in &working_dirs {
        let terragrunt_files = get_all_terragrunt_files(&o, working_dir)?;

        if project_hcl_dirs.is_empty()
            || o.create_hcl_project_childs
            || (o.create_hcl_project_external_childs && *working_dir == git_root)
        {
            let candidates: Vec<&String> = terragrunt_files
                .iter()
                .filter(|path| {
                    let covered = o.create_hcl_project_external_childs
                        && *working_dir == git_root
                        && project_hcl_dirs
                            .iter()
                            .any(|d| path.starts_with(d.as_str()));
                    !covered && !stack_owned(path)
                })
                .collect();
            let created: Vec<Res<Option<Project>>> = candidates
                .par_iter()
                .map(|path| state.create_project(path))
                .collect();
            for (result, path) in created.into_iter().zip(&candidates) {
                let project = match result {
                    Ok(Some(project)) => project,
                    Ok(None) => continue,
                    // One config that cannot be evaluated is skipped with a
                    // warning, so that it cannot take every other project
                    // down with it. Errors about this tool's own settings,
                    // and refused command execution, still stop the run.
                    Err(e) if crate::value::is_fatal(&e) => return Err(e),
                    Err(e) => {
                        warn(&format!(
                            "Skipping {path}: {}",
                            crate::value::display_error(&e)
                        ));
                        failed += 1;
                        continue;
                    }
                };
                if o.preserve_projects {
                    match projects.iter().position(|p| p.dir == project.dir) {
                        Some(i) => projects[i] = project,
                        None => projects.push(project),
                    }
                } else {
                    projects.push(project);
                }
            }
        }

        if !project_hcl_dirs.is_empty() && *working_dir != git_root {
            let project_hcl = project_hcl_dir_map
                .iter()
                .find(|(_, dirs)| dirs.contains(working_dir))
                .map(|(name, _)| name.clone())
                .unwrap_or_default();
            if let Some(project) =
                state.create_hcl_project(&terragrunt_files, working_dir, &project_hcl)?
            {
                projects.push(project);
            }
        }
    }

    if let Some(manager) = &stack_manager {
        let terraform_version =
            |local: &str, dir: &str| state.resolve_terraform_version(local, dir);
        for project in manager.projects(&terraform_version) {
            let existing = if o.preserve_projects {
                projects.iter().position(|p| p.dir == project.dir)
            } else {
                None
            };
            match existing {
                Some(i) => projects[i] = project,
                None => projects.push(project),
            }
        }
    }

    if failed > 0 && projects.is_empty() {
        return Err(format!(
            "generation failed: every discovered module ({failed}) errored; see warnings above"
        ));
    }

    if !o.git_filter.is_empty() {
        let changed = git_changed_files(&git_root, &o.git_filter)?;
        projects.retain(|p| project_touched_by(p, &changed));
    }

    if !o.exclude_paths.is_empty() {
        let patterns = normalize_filter_paths(&o.exclude_paths, &git_root);
        projects.retain(|p| !patterns.iter().any(|ex| dir_glob_matches(ex, &p.dir)));
    }

    // Not a stable sort: projects that share a directory (a stack and a
    // module, say) come out in the order the original's sort leaves them.
    gosort::sort_slice(&mut projects, |a, b| a.dir < b.dir);

    // The cli engine has already ordered its projects, from the
    // dependencies terragrunt reported.
    if (o.execution_order_groups || o.depends_on) && engine == Engine::Library {
        let index: HashMap<String, usize> = projects
            .iter()
            .enumerate()
            .map(|(i, p)| (p.dir.clone(), i))
            .collect();
        let mut has_changes = true;
        let mut round = 0;
        while has_changes && round <= projects.len() {
            has_changes = false;
            for i in 0..projects.len() {
                let mut group: i64 = 0;
                let mut depends_on_list: Vec<String> = Vec::new();
                let dir = projects[i].dir.clone();
                // What the project watches, and what its dependency blocks
                // point at, which need not be watched.
                let mut inputs = projects[i].when_modified.clone().unwrap_or_default();
                if let Some(edges) = state.dep_edges.get(&dir) {
                    inputs.extend(edges.iter().cloned());
                    inputs = unique(inputs);
                }
                for dep in &inputs {
                    let dep_path = paths::dir(&paths::join2(&dir, dep));
                    if dep_path == dir {
                        continue;
                    }
                    let Some(&di) = index.get(&dep_path) else {
                        continue;
                    };
                    if let Some(g) = projects[di].execution_order_group
                        && g + 1 > group
                    {
                        group = g + 1;
                    }
                    // Several watched files can belong to the same project;
                    // it is listed once.
                    if !depends_on_list.contains(&projects[di].name) {
                        depends_on_list.push(projects[di].name.clone());
                    }
                }
                // `index` maps a dir to its last project, as the original's
                // map of pointers does.
                let target = index[&dir];
                if projects[target].execution_order_group != Some(group) {
                    if o.execution_order_groups {
                        projects[target].execution_order_group = Some(group);
                    }
                    if o.depends_on {
                        projects[target].depends_on = depends_on_list;
                    }
                    has_changes = true;
                }
            }
            round += 1;
        }
        if has_changes {
            warn("Computing execution_order_groups failed. Probably cycle exists");
        }
        if o.execution_order_groups {
            // Of several projects in one directory only the last is given
            // a group. The original then crashes on the others while
            // sorting. A stack and a module, or two stacks from a
            // definition file, can share a directory.
            if o.enable_stacks
                && projects.len() > 1
                && let Some(p) = projects.iter().find(|p| p.execution_order_group.is_none())
            {
                return Err(format!(
                    "cannot compute execution_order_group: more than one project has the directory {:?}",
                    p.dir
                ));
            }
            gosort::sort_slice(&mut projects, |a, b| {
                let (ga, gb) = (
                    a.execution_order_group.unwrap_or(0),
                    b.execution_order_group.unwrap_or(0),
                );
                if ga == gb { a.dir < b.dir } else { ga < gb }
            });
        }
    }

    let mut doc: Vec<(String, Y)> = vec![
        ("automerge".into(), Y::Bool(o.automerge)),
        ("parallel_apply".into(), Y::Bool(o.parallel)),
        ("parallel_plan".into(), Y::Bool(o.parallel)),
    ];
    if o.delete_source_branch_on_merge {
        doc.push(("delete_source_branch_on_merge".into(), Y::Bool(true)));
    }
    if !projects.is_empty() {
        doc.push((
            "projects".into(),
            Y::Seq(projects.iter().map(project_yaml).collect()),
        ));
    }
    doc.push(("version".into(), Y::Int(3)));
    // Preserved workflows are carried over as written, so that their key
    // order and comments survive regeneration. So is every top-level key
    // this tool does not manage.
    let mut sections: Vec<String> = Vec::new();
    if let Some(w) = workflows {
        match top_level_section(&old_raw, "workflows") {
            Some(section) => sections.push(section),
            None => doc.push(("workflows".into(), w)),
        }
    }
    for key in top_level_keys(&old_raw) {
        // An explicit flag takes precedence over a preserved key.
        let overridden = o.delete_source_branch_on_merge && key == "delete_source_branch_on_merge";
        if !MANAGED_KEYS.contains(&key.as_str()) && !overridden {
            sections.extend(top_level_section(&old_raw, &key));
        }
    }
    let mut text = yaml::emit(&Y::Map(doc));
    for section in sections {
        text = format!(
            "{}\n{}\n",
            text.trim_end_matches('\n'),
            section.trim_end_matches(['\r', '\n'])
        );
    }
    Ok((text, projects.len()))
}

/// Top-level keys of the output that this tool writes itself.
const MANAGED_KEYS: &[&str] = &[
    "version",
    "automerge",
    "parallel_plan",
    "parallel_apply",
    "projects",
    "workflows",
];

/// The lines of a YAML document that make up the top-level key `key`, as
/// written: from its header up to the next top-level key.
fn top_level_section(yaml_text: &str, key: &str) -> Option<String> {
    let normalised = yaml_text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalised.split('\n').collect();
    let header = format!("{key}:");
    let start = lines.iter().position(|line| {
        let trimmed = line.trim_end_matches([' ', '\t']);
        trimmed == header
            || (trimmed.starts_with(&format!("{header} "))
                && !line.starts_with(' ')
                && !line.starts_with('\t'))
    })?;
    let end = lines[start + 1..]
        .iter()
        .position(|line| {
            !(line.is_empty()
                || line.starts_with(' ')
                || line.starts_with('\t')
                || line.starts_with('-'))
        })
        .map(|i| start + 1 + i)
        .unwrap_or(lines.len());
    let section = lines[start..end].join("\n");
    Some(format!("{}\n", section.trim_end_matches([' ', '\t', '\n'])))
}

fn top_level_keys(yaml_text: &str) -> Vec<String> {
    yaml_text
        .replace("\r\n", "\n")
        .split('\n')
        .filter(|line| {
            !(line.is_empty()
                || line.starts_with(' ')
                || line.starts_with('\t')
                || line.starts_with('#')
                || line.starts_with('-')
                || *line == "---")
        })
        .filter_map(|line| line.find(':').map(|i| line[..i].trim().to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_local_sources() {
        assert_eq!(
            detect_local_source("../modules/vpc", "/repo/live/app").unwrap(),
            Some("/repo/live/modules/vpc".to_string())
        );
        assert_eq!(
            detect_local_source("/repo//_envcommon/x", "/repo/live").unwrap(),
            Some("/repo//_envcommon/x".to_string())
        );
        for remote in [
            "git::git@github.com:org/repo.git//mod?ref=v1",
            "github.com/org/repo//mod",
            "tfr:///terraform-aws-modules/vpc/aws?version=3.5.0",
            "https://example.com/mod.zip",
            "git@github.com:org/repo.git",
            "s3::https://s3.amazonaws.com/bucket/mod",
            "bitbucket.org/org/repo",
        ] {
            assert_eq!(
                detect_local_source(remote, "/repo").unwrap(),
                None,
                "{remote}"
            );
        }
    }

    #[test]
    fn dir_globs_select_a_directory_and_everything_beneath_it() {
        assert!(dir_glob_matches("live/prod", "live/prod"));
        assert!(dir_glob_matches("live/prod/", "live/prod/eu/vpc"));
        assert!(!dir_glob_matches("live/prod", "live/production"));
        assert!(dir_glob_matches("live/*/vpc", "live/prod/vpc/subnets"));
        assert!(!dir_glob_matches("live/*/vpc", "live/prod/eu/vpc"));
        assert!(dir_glob_matches("**/vpc", "live/prod/eu/vpc"));
        assert!(dir_glob_matches("**/prod", "live/prod/eu/vpc"));
        assert!(!dir_glob_matches("**/qa", "live/prod/eu/vpc"));
    }

    #[test]
    fn exclude_patterns_are_made_relative_to_the_root() {
        let got = normalize_filter_paths(&["/repo/live/prod".into(), "live/qa".into()], "/repo/");
        assert_eq!(got, vec!["live/prod".to_string(), "live/qa".to_string()]);
        let outside = normalize_filter_paths(&["/elsewhere/x".into()], "/repo/");
        assert_eq!(outside, vec!["/elsewhere/x".to_string()]);
    }

    #[test]
    fn sections_of_an_old_config_are_taken_as_written() {
        let old = "version: 3\nworkflows:\n  b: 1 # keep me\n  a:\n  - x\ncustom_key: true\nprojects:\n- dir: a\n";
        assert_eq!(
            top_level_section(old, "workflows").unwrap(),
            "workflows:\n  b: 1 # keep me\n  a:\n  - x\n"
        );
        assert_eq!(
            top_level_section(old, "custom_key").unwrap(),
            "custom_key: true\n"
        );
        assert_eq!(top_level_section(old, "missing"), None);
        assert_eq!(
            top_level_keys(old),
            vec!["version", "workflows", "custom_key", "projects"]
        );
    }

    #[test]
    fn subdir_split() {
        assert_eq!(
            source_dir_subdir("/a/b//c/d"),
            ("/a/b".to_string(), "c/d".to_string())
        );
        assert_eq!(
            source_dir_subdir("https://x.com/a//b?ref=1"),
            ("https://x.com/a?ref=1".to_string(), "b".to_string())
        );
    }
}
