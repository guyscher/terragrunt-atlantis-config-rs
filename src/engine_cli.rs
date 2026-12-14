//! The cli engine: discovery by the terragrunt binary. A port of
//! `cmd/engine_cli.go`.
//!
//! Where the library engine evaluates configs itself, this engine asks
//! terragrunt (`terragrunt find --format=json --dependencies --reading
//! --exclude`) which units and stacks there are, what each depends on and
//! which files each one read, and turns the answer into projects. It works
//! with whatever terragrunt is installed, and it watches exactly the files
//! terragrunt read. It cannot see `atlantis_*` locals: terragrunt does not
//! report locals.

use crate::config_guard;
use crate::generate::{self, Opts, Project, unique, warn};
use crate::gojson::{self, Json};
use crate::gosort;
use crate::hclparse;
use crate::hclsyntax;
use crate::paths;
use crate::tg;
use crate::value::{Res, Value, fmt_num};
use regex::bytes::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Library,
    Cli,
}

/// One entry of `terragrunt find --format=json`.
#[derive(Debug, Clone, Default, PartialEq)]
struct Component {
    /// `unit` or `stack`.
    kind: String,
    /// Relative to the discovery root, as are the paths below.
    path: String,
    dependencies: Vec<String>,
    /// The files terragrunt read while parsing the component.
    reading: Vec<String>,
    /// The component's `exclude` block, if it has one.
    exclude: Option<Exclude>,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Exclude {
    condition: bool,
    actions: Vec<String>,
}

impl Exclude {
    /// `excludesPlan`: whether the block takes the component out of a plan.
    /// `apply` leaves it plannable, and `all_except_output` does not: that
    /// exception is about feeding outputs to dependents.
    fn excludes_plan(&self) -> bool {
        self.condition
            && self.actions.iter().any(|action| {
                matches!(
                    action.to_lowercase().trim(),
                    "plan" | "all" | "all_except_output"
                )
            })
    }
}

fn cli_error(msg: impl AsRef<str>) -> String {
    format!("cli engine: {}", msg.as_ref())
}

// ---------------------------------------------------------------------------
// The terragrunt binary
// ---------------------------------------------------------------------------

/// Go's `exec.LookPath("terragrunt")`. The first directory of `PATH` that
/// has an executable of that name decides: when that directory is relative
/// Go refuses the result, and the binary counts as not found.
fn look_path(name: &str) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH").unwrap_or_default();
    if path.is_empty() {
        return None;
    }
    for dir in path.as_bytes().split(|c| *c == b':') {
        let dir = String::from_utf8_lossy(dir);
        let dir = if dir.is_empty() { "." } else { &*dir };
        let candidate = paths::join2(dir, name);
        let executable = std::fs::metadata(&candidate)
            .is_ok_and(|m| !m.is_dir() && m.permissions().mode() & 0o111 != 0);
        if executable {
            return paths::is_abs(&candidate).then_some(candidate);
        }
    }
    None
}

/// `locateTerragruntCLI`
fn locate_terragrunt() -> Res<String> {
    look_path("terragrunt").ok_or_else(|| {
        cli_error(
            "terragrunt binary not found on PATH; install terragrunt v1+ or use --engine=library",
        )
    })
}

static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"v?([0-9]+)\.([0-9]+)\.([0-9]+)").unwrap());

/// The major version in the output of `--version`.
fn parse_major(output: &[u8]) -> Option<i64> {
    let found = VERSION.captures(output)?;
    // A number too large to read counts as 0, as in the original.
    let digits = String::from_utf8_lossy(&found[1]);
    Some(digits.parse().unwrap_or(0))
}

/// `terragruntCLIMajor`: `None` when the version cannot be determined.
fn terragrunt_major(bin: &str) -> Option<i64> {
    let out = std::process::Command::new(bin)
        .arg("--version")
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_major(&out.stdout)
}

/// `resolveEngine`: the engine a value of `--engine` stands for. `auto` is
/// the cli engine when terragrunt v1 or later is on `PATH` and the library
/// engine otherwise. Any other value is the library engine.
pub fn resolve_engine(flag: &str) -> Engine {
    match flag {
        "cli" => Engine::Cli,
        "auto" => match locate_terragrunt()
            .ok()
            .and_then(|bin| terragrunt_major(&bin))
        {
            Some(major) if major >= 1 => Engine::Cli,
            _ => Engine::Library,
        },
        _ => Engine::Library,
    }
}

/// `runTerragruntFind`: runs discovery in `root` and decodes its answer.
fn run_terragrunt_find(bin: &str, root: &str) -> Res<Vec<Component>> {
    let out = std::process::Command::new(bin)
        .args([
            "--log-disable",
            "--no-color",
            "--working-dir",
            root,
            "find",
            "--format=json",
            "--dependencies",
            "--reading",
            "--exclude",
        ])
        .current_dir(root)
        // Terragrunt evaluates the repository's configs: it gets no
        // credentials it has no use for.
        .env_clear()
        .envs(config_guard::scrubbed_env())
        .stdin(std::process::Stdio::null())
        .output();
    let failed = |err: String, stderr: &[u8]| {
        cli_error(format!(
            "`terragrunt find` failed: {err}\n{}",
            String::from_utf8_lossy(stderr).trim()
        ))
    };
    let out = out.map_err(|e| failed(e.to_string(), b""))?;
    if !out.status.success() {
        let status = match out.status.code() {
            Some(code) => format!("exit status {code}"),
            None => out.status.to_string(),
        };
        return Err(failed(status, &out.stderr));
    }
    parse_find_output(&out.stdout).map_err(|e| {
        cli_error(format!(
            "could not parse `terragrunt find` output as JSON: {e}"
        ))
    })
}

/// Whether Go's `encoding/json` takes the key `key` for the field tagged
/// `field`: it compares without regard to case, by Unicode's simple folding.
fn key_is(key: &str, field: &str) -> bool {
    let fold = |c: char| match c {
        '\u{17f}' => 's',
        '\u{212a}' => 'k',
        c => c.to_ascii_lowercase(),
    };
    key.chars().map(fold).eq(field.chars())
}

fn kind_of(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "bool",
        Json::Number => "number",
        Json::Str(_) => "string",
        Json::Arr(_) => "array",
        Json::Obj(_) => "object",
    }
}

/// Decodes the output of `terragrunt find` as Go's `json.Unmarshal` decodes
/// it into the original's component type: keys it does not know are
/// ignored, `null` leaves a field as it is, and a value of the wrong type
/// is an error.
fn parse_find_output(stdout: &[u8]) -> Res<Vec<Component>> {
    let doc = gojson::decode_document(stdout).ok_or("invalid JSON")?;
    let mismatch = |value: &Json, want: &str| -> String {
        format!(
            "cannot unmarshal {} into a value of type {want}",
            kind_of(value)
        )
    };
    let string = |value: &Json, into: &mut String| -> Res<()> {
        match value {
            Json::Str(s) => *into = s.clone(),
            Json::Null => {}
            other => return Err(mismatch(other, "string")),
        }
        Ok(())
    };
    let strings = |value: &Json, into: &mut Vec<String>| -> Res<()> {
        into.clear();
        match value {
            Json::Null => {}
            Json::Arr(items) => {
                for item in items {
                    let mut s = String::new();
                    string(item, &mut s)?;
                    into.push(s);
                }
            }
            other => return Err(mismatch(other, "[]string")),
        }
        Ok(())
    };
    let items = match &doc {
        Json::Null => return Ok(Vec::new()),
        Json::Arr(items) => items,
        other => return Err(mismatch(other, "[]component")),
    };
    let mut components = Vec::with_capacity(items.len());
    for item in items {
        let mut c = Component::default();
        match item {
            Json::Null => {}
            Json::Obj(members) => {
                for (key, value) in members {
                    if key_is(key, "type") {
                        string(value, &mut c.kind)?;
                    } else if key_is(key, "path") {
                        string(value, &mut c.path)?;
                    } else if key_is(key, "dependencies") {
                        strings(value, &mut c.dependencies)?;
                    } else if key_is(key, "reading") {
                        strings(value, &mut c.reading)?;
                    } else if key_is(key, "exclude") {
                        match value {
                            Json::Null => c.exclude = None,
                            Json::Obj(fields) => {
                                let exclude = c.exclude.get_or_insert_default();
                                for (key, value) in fields {
                                    if key_is(key, "if") {
                                        match value {
                                            Json::Bool(b) => exclude.condition = *b,
                                            Json::Null => {}
                                            other => return Err(mismatch(other, "bool")),
                                        }
                                    } else if key_is(key, "actions") {
                                        strings(value, &mut exclude.actions)?;
                                    }
                                }
                            }
                            other => return Err(mismatch(other, "exclude")),
                        }
                    }
                }
            }
            other => return Err(mismatch(other, "component")),
        }
        // Terragrunt writes the separators of the system it runs on.
        // Forward slashes from here on, whatever wrote the output.
        let norm = |s: &mut String| *s = s.replace('\\', "/");
        norm(&mut c.path);
        c.dependencies.iter_mut().for_each(norm);
        c.reading.iter_mut().for_each(norm);
        components.push(c);
    }
    Ok(components)
}

// ---------------------------------------------------------------------------
// Watch lists
// ---------------------------------------------------------------------------

/// `filepath.Match` for the two patterns of a project's own files.
fn is_own_config_file(name: &str) -> bool {
    paths::glob_match("*.hcl", name) == Some(true) || paths::glob_match("*.tf*", name) == Some(true)
}

/// `watchEntryForPath`: a path relative to the discovery root, as a
/// `when_modified` entry of the component in `component_dir`.
fn watch_entry_for_path(component_dir: &str, file_path: &str) -> String {
    paths::rel(component_dir, file_path).unwrap_or_else(|_| file_path.to_string())
}

/// `componentWatchFiles`: the component's own files, and every file
/// terragrunt read for it (included configs, values files, shared HCL).
fn component_watch_files(c: &Component) -> Vec<String> {
    let mut watch: Vec<String> = vec!["*.hcl".into(), "*.tf*".into()];
    if c.kind == "stack" {
        // `terragrunt stack run` plans every unit under the stack's
        // directory.
        watch.push("**/*.hcl".into());
        watch.push("**/*.tf*".into());
    }
    for file in &c.reading {
        let entry = watch_entry_for_path(&c.path, file);
        // A file of the component's own directory that the patterns above
        // already cover.
        if paths::dir(&entry) == "." && is_own_config_file(&entry) {
            continue;
        }
        watch.push(entry);
    }
    watch
}

/// `isAncestorDir`: whether `ancestor` is a proper parent directory of
/// `dir`.
fn is_ancestor_dir(ancestor: &str, dir: &str) -> bool {
    paths::rel(ancestor, dir).is_ok_and(|rel| rel != "." && rel != ".." && !rel.starts_with("../"))
}

/// `ancestorReadingWatch`: the files an ancestor dependency reads from
/// beneath its own directory, except those its own patterns cover.
fn ancestor_reading_watch(component_dir: &str, ancestor: &str, reading: &[String]) -> Vec<String> {
    let mut watch = Vec::new();
    for file in reading {
        if !is_ancestor_dir(ancestor, file) {
            continue;
        }
        if paths::clean(&paths::dir(file)) == paths::clean(ancestor)
            && is_own_config_file(&paths::base(file))
        {
            continue;
        }
        watch.push(watch_entry_for_path(component_dir, file));
    }
    watch
}

/// `dependencyWatchDirs`: the directories of a component's dependencies as
/// `when_modified` patterns.
///
/// A dependency that is a parent directory of the component (a unit whose
/// directory also holds its dependents) is watched like any other when
/// `recursive_ancestors` is set. When it is not, only the ancestor's own
/// files are watched, and the files it reads from beneath its directory:
/// what else is under there are other projects, and watching them would
/// plan every dependent whenever one of its siblings changes.
fn dependency_watch_dirs(
    component_dir: &str,
    deps: &[String],
    recursive_ancestors: bool,
    reading: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    let mut watch = Vec::new();
    for dep in deps {
        let rel_dir = watch_entry_for_path(component_dir, dep);
        if !recursive_ancestors && is_ancestor_dir(dep, component_dir) {
            watch.push(format!("{rel_dir}/*.hcl"));
            watch.push(format!("{rel_dir}/*.tf*"));
            let read = reading.get(dep).map(Vec::as_slice).unwrap_or(&[]);
            watch.extend(ancestor_reading_watch(component_dir, dep, read));
            continue;
        }
        watch.push(format!("{rel_dir}/**/*.hcl"));
        watch.push(format!("{rel_dir}/**/*.tf*"));
    }
    watch
}

// ---------------------------------------------------------------------------
// What terragrunt does not report
// ---------------------------------------------------------------------------

/// `hasTerraformSource`: whether a config could be a project of its own: it
/// includes another config, or its `terraform` block has a `source`. Read
/// from the text, line by line, as the original reads it.
fn has_terraform_source(config_file: &str) -> bool {
    let Ok(raw) = std::fs::read(config_file) else {
        return false;
    };
    let raw = String::from_utf8_lossy(&raw);
    // A config with an include block is a child, source or not.
    if raw
        .split('\n')
        .map(str::trim)
        .any(|line| line.starts_with("include") && line.contains('{'))
    {
        return true;
    }
    let mut in_terraform = false;
    let mut depth: i64 = 0;
    for line in raw.split('\n').map(str::trim) {
        if line.starts_with("//") || line.starts_with('#') {
            continue;
        }
        if in_terraform && line.starts_with("source") && line.contains('=') {
            return true;
        }
        let opens = line.matches('{').count() as i64;
        let closes = line.matches('}').count() as i64;
        if !in_terraform && line.starts_with("terraform") && opens > 0 {
            in_terraform = true;
            depth = opens - closes;
            continue;
        }
        if in_terraform {
            // Nested blocks (extra_arguments) do not end the search.
            depth += opens - closes;
            if depth <= 0 {
                break;
            }
        }
    }
    false
}

/// What the `source` of a `unit` or `stack` block comes to without
/// variables or functions, as decoding it into a string gives it: a number
/// or a bool is written out, anything that needs evaluating is nothing.
fn literal_source(expr: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(expr).ok()?;
    let body = hclparse::parse(&format!("source = {text}\n")).ok()?;
    let (_, expr) = body.attrs.first()?;
    match tg::eval_literal(expr).ok()? {
        Value::Str(s) => Some(s.to_string()),
        Value::Num(n) => Some(fmt_num(n)),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// `stackLocalSourceDirs`: the directories a stack file names as sources of
/// its units and nested stacks, relative to the discovery root. Terragrunt
/// reports no dependency of a stack on the catalog it is generated from,
/// so without these a change to a shared unit would never plan the stack.
/// Only sources written out literally are found.
fn stack_local_source_dirs(stack_file: &str, root: &str) -> Vec<String> {
    let Ok(raw) = std::fs::read(stack_file) else {
        return Vec::new();
    };
    let Ok(body) = hclsyntax::parse_config(&raw) else {
        return Vec::new();
    };
    let stack_dir = paths::dir(stack_file);
    let mut dirs = Vec::new();
    // All units first, then all stacks, each in the order written. A block
    // needs exactly one label to count.
    for kind in ["unit", "stack"] {
        for block in body
            .blocks
            .iter()
            .filter(|b| b.kind == kind && b.labels == 1)
        {
            let Some(attr) = block.body.attrs.iter().find(|a| a.name == "source") else {
                continue;
            };
            let Some(mut source) = literal_source(&raw[attr.expr.clone()]) else {
                continue;
            };
            if source.is_empty() {
                continue;
            }
            if !paths::is_abs(&source) {
                source = paths::join2(&stack_dir, &source);
            }
            if let Ok(rel) = paths::rel(root, &source)
                && !rel.starts_with("..")
            {
                dirs.push(rel);
            }
        }
    }
    dirs
}

/// `transitiveDependencies`: every dependency of each component, direct or
/// not. Terragrunt reports direct edges only.
fn transitive_dependencies(
    components: &[Component],
    direct: &HashMap<String, Vec<String>>,
) -> HashMap<String, Vec<String>> {
    fn visit(
        path: &str,
        direct: &HashMap<String, Vec<String>>,
        memo: &mut HashMap<String, Vec<String>>,
        seen: &mut HashSet<String>,
    ) -> Vec<String> {
        if let Some(done) = memo.get(path) {
            return done.clone();
        }
        // A cycle. Terragrunt rejects it when it runs.
        if !seen.insert(path.to_string()) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for dep in direct.get(path).map(Vec::as_slice).unwrap_or(&[]) {
            out.push(dep.clone());
            out.extend(visit(dep, direct, memo, seen));
        }
        let out = unique(out);
        memo.insert(path.to_string(), out.clone());
        out
    }
    let mut memo = HashMap::new();
    let mut result = HashMap::new();
    for c in components {
        let deps = visit(&c.path, direct, &mut memo, &mut HashSet::new());
        result.insert(c.path.clone(), deps);
    }
    result
}

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

/// `cliEngineProjects`: the projects for the components terragrunt found.
fn cli_engine_projects(o: &Opts, mut components: Vec<Component>) -> Res<Vec<Project>> {
    let root = o.git_root.as_str();

    // What every component reads, before any is dropped below: a dependency
    // that is not a project itself still changes when a file it reads
    // changes, and its dependents have to watch that file.
    let reading_by_path: HashMap<String, Vec<String>> = components
        .iter()
        .map(|c| (c.path.clone(), c.reading.clone()))
        .collect();

    // As in the library engine, a config with no terraform source (a root
    // include, a wrapper) is not a project.
    if o.ignore_parent_terragrunt {
        components.retain(|c| {
            c.kind == "stack"
                || has_terraform_source(&paths::join(&[root, &c.path, "terragrunt.hcl"]))
        });
    }

    // Terragrunt's own `exclude` blocks are this engine's `atlantis_skip`.
    components.retain(|c| !c.exclude.as_ref().is_some_and(Exclude::excludes_plan));

    let before = components.len();
    if !o.filter_paths.is_empty() {
        let filters = generate::normalize_filter_paths(&o.filter_paths, root);
        components.retain(|c| {
            filters
                .iter()
                .any(|f| generate::dir_glob_matches(f, &c.path))
        });
        if components.is_empty() && before > 0 {
            return Err(cli_error(format!(
                "--filter {:?} matched no discovered components",
                o.filter_paths.join(", ")
            )));
        }
    }

    let stack_sources = |c: &Component| -> Vec<String> {
        stack_local_source_dirs(&paths::join(&[root, &c.path, "terragrunt.stack.hcl"]), root)
    };

    // A stack owns everything under its directory: `terragrunt stack run`
    // plans all of it, nested and generated stacks included. Nothing in
    // there is a project of its own, and neither is a unit that a stack
    // uses as a source.
    let stack_dirs: Vec<String> = components
        .iter()
        .filter(|c| c.kind == "stack")
        .map(|c| c.path.clone())
        .collect();
    if !stack_dirs.is_empty() {
        let source_dirs: HashSet<String> = components
            .iter()
            .filter(|c| c.kind == "stack")
            .flat_map(&stack_sources)
            .collect();
        components.retain(|c| {
            let owned = stack_dirs
                .iter()
                .any(|dir| c.path.starts_with(&format!("{dir}/")));
            !owned && !(c.kind == "unit" && source_dirs.contains(&c.path))
        });
    }

    let direct: HashMap<String, Vec<String>> = components
        .iter()
        .map(|c| (c.path.clone(), c.dependencies.clone()))
        .collect();
    let transitive;
    let dep_graph = if o.cascade_dependencies {
        transitive = transitive_dependencies(&components, &direct);
        &transitive
    } else {
        &direct
    };

    let mut projects: Vec<Project> = Vec::with_capacity(components.len());
    for c in &components {
        let mut watch = component_watch_files(c);
        if !o.ignore_dependency_blocks {
            let deps = dep_graph.get(&c.path).map(Vec::as_slice).unwrap_or(&[]);
            watch.extend(dependency_watch_dirs(
                &c.path,
                deps,
                !o.disable_watch_ancestor_dependencies_recursively,
                &reading_by_path,
            ));
        }
        if c.kind == "stack" {
            for source_dir in stack_sources(c) {
                if source_dir == c.path {
                    continue;
                }
                let rel_dir = watch_entry_for_path(&c.path, &source_dir);
                watch.push(format!("{rel_dir}/**/*.hcl"));
                watch.push(format!("{rel_dir}/**/*.tf*"));
            }
        }
        // Sorted: the order terragrunt reports things in depends on how
        // the file system lists them.
        let mut watch = unique(watch);
        watch.sort();

        let mut project = Project {
            dir: if c.path.is_empty() {
                ".".into()
            } else {
                c.path.clone()
            },
            workflow: if c.kind == "stack" && !o.stack_workflow.is_empty() {
                o.stack_workflow.clone()
            } else {
                o.default_workflow.clone()
            },
            terraform_version: generate::resolve_terraform_version(
                o,
                "",
                &paths::join2(root, &c.path),
            ),
            terraform_distribution: o.default_terraform_distribution.clone(),
            autoplan_enabled: o.autoplan,
            when_modified: Some(watch),
            apply_requirements: (!o.default_apply_requirements.is_empty())
                .then(|| o.default_apply_requirements.clone()),
            ..Default::default()
        };
        generate::project_names(o, &mut project);
        projects.push(project);
    }

    // Ordering comes straight from the dependencies terragrunt reported,
    // not from what ended up in `when_modified`.
    if o.execution_order_groups || o.depends_on {
        apply_ordering(o, &mut projects, dep_graph);
    }

    if o.execution_order_groups {
        gosort::sort_slice(&mut projects, |a, b| {
            match (a.execution_order_group, b.execution_order_group) {
                (Some(x), Some(y)) if x != y => x < y,
                _ => a.dir < b.dir,
            }
        });
    } else {
        gosort::sort_slice(&mut projects, |a, b| a.dir < b.dir);
    }
    Ok(projects)
}

/// `applyCLIOrdering`: `execution_order_group` and `depends_on` from the
/// dependency edges, among the projects that were kept.
fn apply_ordering(o: &Opts, projects: &mut [Project], edges: &HashMap<String, Vec<String>>) {
    // Of several projects in one directory the last one stands for it.
    let included: HashMap<String, usize> = projects
        .iter()
        .enumerate()
        .map(|(i, p)| (p.dir.clone(), i))
        .collect();
    let deps_of = |dir: &str| edges.get(dir).map(Vec::as_slice).unwrap_or(&[]);
    let mut groups: HashMap<String, i64> = HashMap::new();

    let mut changed = true;
    let mut rounds = 0;
    while changed && rounds <= projects.len() {
        changed = false;
        for project in projects.iter_mut() {
            let current = groups.get(&project.dir).copied().unwrap_or(0);
            let mut best = current;
            for dep in deps_of(&project.dir) {
                if !included.contains_key(dep) || *dep == project.dir {
                    continue;
                }
                best = best.max(groups.get(dep).copied().unwrap_or(0) + 1);
            }
            let unset = o.execution_order_groups && project.execution_order_group.is_none();
            if best != current || unset {
                groups.insert(project.dir.clone(), best);
                if o.execution_order_groups {
                    project.execution_order_group = Some(best);
                }
                changed = true;
            }
        }
        rounds += 1;
    }
    if changed {
        warn("Computing execution_order_groups failed. Probably cycle exists");
    }

    if o.depends_on {
        for i in 0..projects.len() {
            if projects[i].name.is_empty() {
                continue;
            }
            let mut names: Vec<String> = Vec::new();
            for dep in deps_of(&projects[i].dir) {
                let Some(&at) = included.get(dep) else {
                    continue;
                };
                let name = &projects[at].name;
                if name.is_empty() || *dep == projects[i].dir || names.contains(name) {
                    continue;
                }
                names.push(name.clone());
            }
            projects[i].depends_on = names;
        }
    }
}

/// `generateProjectsWithCLIEngine`
pub fn generate_projects(o: &Opts) -> Res<Vec<Project>> {
    if !o.project_hcl_files.is_empty() {
        return Err(cli_error(
            "--project-hcl-files is not supported with --engine=cli",
        ));
    }

    // Before terragrunt is started: discovery evaluates the repository's
    // configs, and a function in them that runs a command would run.
    if o.allow_config_command_execution {
        warn(config_guard::ALLOW_WARNING);
    } else {
        config_guard::guard_config_tree(&o.git_root)?;
    }

    let bin = locate_terragrunt()?;
    let components = match run_terragrunt_find(&bin, &o.git_root) {
        Ok(components) => components,
        Err(e) => {
            // Terragrunt before v1 has no such command.
            return Err(match terragrunt_major(&bin) {
                Some(major) if major < 1 => cli_error(format!(
                    "terragrunt v0.{major} binary incompatible with the cli engine (need terragrunt v1+); use --engine=library or install terragrunt v1"
                )),
                _ => e,
            });
        }
    };
    cli_engine_projects(o, components)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn unit(path: &str, deps: &[&str]) -> Component {
        Component {
            kind: "unit".into(),
            path: path.into(),
            dependencies: strs(deps),
            ..Default::default()
        }
    }

    #[test]
    fn parses_find_output() {
        let out = br#"[
  {"type": "unit", "path": "catalog/db", "dependencies": ["catalog/vpc"],
   "reading": ["catalog/db/terragrunt.hcl", "root.hcl"]},
  {"type": "stack", "path": "live/prod"},
  {"type": "unit", "path": "live\\win", "dependencies": ["live\\dep"], "reading": null,
   "exclude": {"if": true, "actions": ["plan"], "no_run": false}, "unknown": [1, {"a": null}]}
]"#;
        let got = parse_find_output(out).unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(
            got[0],
            Component {
                kind: "unit".into(),
                path: "catalog/db".into(),
                dependencies: strs(&["catalog/vpc"]),
                reading: strs(&["catalog/db/terragrunt.hcl", "root.hcl"]),
                exclude: None,
            }
        );
        assert_eq!(
            (got[1].kind.as_str(), got[1].path.as_str()),
            ("stack", "live/prod")
        );
        assert!(got[1].dependencies.is_empty() && got[1].exclude.is_none());
        assert_eq!(got[2].path, "live/win");
        assert_eq!(got[2].dependencies, strs(&["live/dep"]));
        assert_eq!(
            got[2].exclude,
            Some(Exclude {
                condition: true,
                actions: strs(&["plan"]),
            })
        );
    }

    #[test]
    fn find_output_is_decoded_as_go_decodes_it() {
        assert_eq!(parse_find_output(b"null").unwrap(), Vec::new());
        assert_eq!(parse_find_output(b"[]").unwrap(), Vec::new());
        assert_eq!(
            parse_find_output(b"[null]").unwrap(),
            vec![Component::default()]
        );
        // Keys match without regard to case; null leaves a string alone.
        let got = parse_find_output(br#"[{"Type": "unit", "PATH": "a", "path": null}]"#).unwrap();
        assert_eq!((got[0].kind.as_str(), got[0].path.as_str()), ("unit", "a"));
        let got = parse_find_output(br#"[{"exclude": {"if": true}, "exclude": null}]"#).unwrap();
        assert_eq!(got[0].exclude, None);
        for bad in [
            "",
            "{}",
            "\"x\"",
            "[1]",
            "[{\"path\": 1}]",
            "[{\"dependencies\": \"a\"}]",
            "[{\"reading\": [1]}]",
            "[{\"exclude\": true}]",
            "[{\"exclude\": {\"if\": \"yes\"}}]",
            "[{\"path\": \"a\"}] trailing",
            "[{\"path\": \"a\"},]",
        ] {
            assert!(parse_find_output(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn exclude_blocks() {
        let ex = |condition: bool, actions: &[&str]| Exclude {
            condition,
            actions: strs(actions),
        };
        assert!(!ex(false, &["all"]).excludes_plan());
        assert!(ex(true, &["plan"]).excludes_plan());
        assert!(ex(true, &["all"]).excludes_plan());
        assert!(ex(true, &["all_except_output"]).excludes_plan());
        assert!(!ex(true, &["apply"]).excludes_plan());
        assert!(!ex(true, &["nonsense"]).excludes_plan());
        assert!(ex(true, &["apply", "plan"]).excludes_plan());
        assert!(!ex(true, &[]).excludes_plan());
        assert!(ex(true, &[" ALL "]).excludes_plan());
    }

    #[test]
    fn versions() {
        assert_eq!(parse_major(b"terragrunt version v1.2.1\n"), Some(1));
        assert_eq!(parse_major(b"terragrunt version 0.99.5"), Some(0));
        assert_eq!(parse_major(b"v12.0.3-rc1"), Some(12));
        assert_eq!(parse_major(b"no version here 1.2"), None);
        assert_eq!(parse_major(b"v99999999999999999999.0.0"), Some(0));
    }

    #[test]
    fn a_components_own_watch_list() {
        let mut c = unit("live/app", &[]);
        c.reading = strs(&[
            "live/app/terragrunt.hcl",
            "live/shared.hcl",
            "live/app/vars.json",
        ]);
        assert_eq!(
            component_watch_files(&c),
            strs(&["*.hcl", "*.tf*", "../shared.hcl", "vars.json"])
        );
        let stack = Component {
            kind: "stack".into(),
            path: "live/prod".into(),
            ..Default::default()
        };
        assert_eq!(
            component_watch_files(&stack),
            strs(&["*.hcl", "*.tf*", "**/*.hcl", "**/*.tf*"])
        );
        // A file outside the root cannot be made relative: it is kept as
        // reported.
        let mut c = unit("live/app", &[]);
        c.reading = strs(&["/etc/shared.hcl", "live/app/main.tf.json"]);
        assert_eq!(
            component_watch_files(&c),
            strs(&["*.hcl", "*.tf*", "/etc/shared.hcl"])
        );
    }

    #[test]
    fn dependency_watch_lists() {
        let deps = strs(&["live/ws", "live/net/vpc", "live/ws/config/job/nested"]);
        let reading: HashMap<String, Vec<String>> = HashMap::from([(
            "live/ws".to_string(),
            strs(&[
                "live/ws/terragrunt.hcl",
                "live/ws/config/common.hcl",
                "live/ws/config/job/in.json",
                "live/root.hcl",
            ]),
        )]);
        assert_eq!(
            dependency_watch_dirs("live/ws/config/job", &deps, false, &reading),
            strs(&[
                "../../*.hcl",
                "../../*.tf*",
                "../common.hcl",
                "in.json",
                "../../../net/vpc/**/*.hcl",
                "../../../net/vpc/**/*.tf*",
                "nested/**/*.hcl",
                "nested/**/*.tf*",
            ])
        );
        assert_eq!(
            dependency_watch_dirs("live/ws/config/job", &deps, true, &reading),
            strs(&[
                "../../**/*.hcl",
                "../../**/*.tf*",
                "../../../net/vpc/**/*.hcl",
                "../../../net/vpc/**/*.tf*",
                "nested/**/*.hcl",
                "nested/**/*.tf*",
            ])
        );
    }

    #[test]
    fn ancestors() {
        for (ancestor, dir, want) in [
            ("live/ws", "live/ws/job", true),
            ("live/ws", "live/ws/config/jobs/a", true),
            ("live/ws", "live/ws", false),
            ("live/ws", "live", false),
            ("live/ws", "live/net/vpc", false),
            ("live/app", "live/app2/job", false),
            ("live/ws", "live/ws/..foo", true),
            (".", "live/ws", true),
            (".", ".", false),
            ("live/ws", ".", false),
        ] {
            assert_eq!(is_ancestor_dir(ancestor, dir), want, "{ancestor} {dir}");
        }
    }

    #[test]
    fn transitive() {
        let components = vec![
            unit("a", &["b"]),
            unit("b", &["c"]),
            unit("c", &[]),
            unit("loop1", &["loop2"]),
            unit("loop2", &["loop1"]),
        ];
        let direct: HashMap<String, Vec<String>> = components
            .iter()
            .map(|c| (c.path.clone(), c.dependencies.clone()))
            .collect();
        let got = transitive_dependencies(&components, &direct);
        assert_eq!(got["a"], strs(&["b", "c"]));
        assert_eq!(got["c"], Vec::<String>::new());
        // A cycle ends where it comes back to its start.
        assert_eq!(got["loop1"], strs(&["loop2", "loop1"]));
        assert_eq!(got["loop2"], strs(&["loop1"]));
    }

    #[test]
    fn ordering_from_edges() {
        let o = Opts {
            execution_order_groups: true,
            depends_on: true,
            create_project_name: true,
            ..Default::default()
        };
        let components = vec![
            unit("dependency", &[]),
            unit("depender", &["dependency"]),
            unit(
                "depender_on_depender",
                &["depender", "depender_on_depender/nested"],
            ),
            unit("depender_on_depender/nested", &["dependency"]),
        ];
        let projects = cli_engine_projects(&o, components).unwrap();
        let summary: Vec<(&str, Option<i64>, Vec<String>)> = projects
            .iter()
            .map(|p| {
                (
                    p.dir.as_str(),
                    p.execution_order_group,
                    p.depends_on.clone(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("dependency", Some(0), vec![]),
                ("depender", Some(1), strs(&["dependency"])),
                (
                    "depender_on_depender/nested",
                    Some(1),
                    strs(&["dependency"])
                ),
                (
                    "depender_on_depender",
                    Some(2),
                    strs(&["depender", "depender_on_depender_nested"])
                ),
            ]
        );
    }

    #[test]
    fn terraform_source_is_read_from_the_text() {
        let dir = std::env::temp_dir().join(format!("tac-cli-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("terragrunt.hcl");
        let check = |text: &str| -> bool {
            std::fs::write(&file, text).unwrap();
            has_terraform_source(&file.to_string_lossy())
        };
        assert!(check("terraform {\n  source = \"../m\"\n}\n"));
        assert!(check(
            "include \"root\" {\n  path = find_in_parent_folders()\n}\n"
        ));
        assert!(check(
            "terraform {\n  extra_arguments \"x\" {\n    commands = [\"plan\"]\n  }\n  source = \"../m\"\n}\n"
        ));
        assert!(!check("locals {\n  source = \"x\"\n}\n"));
        assert!(!check("terraform {\n  # source = \"../m\"\n}\n"));
        assert!(!check("terraform {\n}\nsource = \"x\"\n"));
        // The block and its source on one line are not seen.
        assert!(!check("terraform { source = \"../m\" }\n"));
        assert!(!check(""));
        assert!(!has_terraform_source(
            &dir.join("missing.hcl").to_string_lossy()
        ));

        let stack = dir.join("live/prod/terragrunt.stack.hcl");
        std::fs::create_dir_all(stack.parent().unwrap()).unwrap();
        std::fs::write(
            &stack,
            "locals {\n  env = \"prod\"\n}\nstack \"s\" {\n  source = \"../../catalog/mini\"\n  path = \"s\"\n}\nunit \"a\" {\n  source = \"../../catalog/${\"vpc\"}\"\n  path = \"a\"\n}\nunit \"b\" {\n  source = \"${local.env}/x\"\n  path = \"b\"\n}\nunit \"c\" {\n  source = \"/elsewhere/unit\"\n  path = \"c\"\n}\nunit {\n  source = \"../../catalog/unlabelled\"\n}\nunit \"d\" {\n  path = \"d\"\n}\n",
        )
        .unwrap();
        let root = format!("{}/", dir.to_string_lossy());
        assert_eq!(
            stack_local_source_dirs(&stack.to_string_lossy(), &root),
            strs(&["catalog/vpc", "catalog/mini"])
        );
        std::fs::write(&stack, "unit \"a\" {\n  source = \"../x\"\n").unwrap();
        assert!(stack_local_source_dirs(&stack.to_string_lossy(), &root).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
