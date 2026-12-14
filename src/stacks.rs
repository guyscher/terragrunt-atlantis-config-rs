//! Terragrunt stacks (`--enable-stacks`). A port of `cmd/stack.go`,
//! `cmd/parse_stack_hcl.go` and `cmd/parse_stack_file.go`.
//!
//! A stack is one Atlantis project that stands for a group of terragrunt
//! units. Stacks come from `terragrunt.stack.hcl` files, which own the
//! directory they are in, and from an optional YAML/JSON definition file
//! that assigns existing modules to named stacks. Modules that belong to a
//! stack get no project of their own; what they would have watched is
//! watched by the stack's project instead.
//!
//! The original's quirks are kept, since they decide the output: see the
//! comments on `matches_glob`, `normalize_module_dir` and `watch_paths`.

use crate::generate::{Project, unique, warn};
use crate::hclparse::{self, Block, Body};
use crate::paths;
use crate::tg::{self, StackScope};
use crate::value::{Res, Value};
use crate::yaml::{self, Y};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

static NAME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9_-]+").unwrap());

/// Directories that are never searched: git's own, and the ones terragrunt
/// generates.
const SKIPPED_DIRS: &[&str] = &[".git", ".terragrunt-stack", ".terragrunt-cache"];

const STACK_FILE: &str = "terragrunt.stack.hcl";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stack {
    /// The stack file's directory relative to the repository root, or the
    /// name given in the definition file.
    pub name: String,
    /// Directories (relative to the root) holding a `terragrunt.hcl` that
    /// belong to the stack.
    pub modules: Vec<String>,
    /// Local directories that the units' `source` attributes point at.
    pub unit_sources: Vec<String>,
    /// Glob patterns from the definition file.
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    /// Absolute paths, possibly ending in a glob, that the units read from
    /// outside the stack.
    pub extra_watch_paths: Vec<String>,
    /// Names of the stacks this one depends on.
    pub dependencies: Vec<String>,
    pub workflow: String,
    pub autoplan: bool,
    pub apply_requirements: Vec<String>,
    pub workspace: String,
    pub terraform_version: String,
    pub execution_order: i64,
    /// The stack file relative to the root. Empty for a stack from the
    /// definition file.
    pub source: String,
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    /// Absolute path of the repository root, with a trailing slash.
    pub git_root: String,
    /// Absolute path of the definition file, or empty.
    pub definition_file: String,
    pub stack_workflow: String,
    pub default_workflow: String,
    pub create_project_name: bool,
    pub create_workspace: bool,
    pub autoplan: bool,
    pub default_terraform_distribution: String,
    pub cascade_dependencies: bool,
}

/// Everything a config depends on, as the generator computes it for a
/// regular project. `None` when the config cannot be evaluated or is not a
/// project.
pub type Cascade<'a> = &'a dyn Fn(&str) -> Option<Arc<Vec<String>>>;

pub struct Manager {
    settings: Settings,
    stacks: Vec<Stack>,
    module_to_stacks: HashMap<String, Vec<String>>,
    stack_to_modules: HashMap<String, Vec<String>>,
}

impl Manager {
    pub fn new(settings: Settings) -> Self {
        Manager {
            settings,
            stacks: Vec::new(),
            module_to_stacks: HashMap::new(),
            stack_to_modules: HashMap::new(),
        }
    }

    /// `DiscoverStacks`: stack files first, then the definition file.
    /// Returns the number of stacks. On an error there are none, not even
    /// the ones that were found before it.
    pub fn discover(&mut self, cascade: Cascade) -> Res<usize> {
        let mut stacks = self.load_stack_files(cascade)?;
        if !self.settings.definition_file.is_empty() {
            stacks.extend(load_definition_file(&self.settings.definition_file)?);
        }
        self.stacks = stacks;
        Ok(self.stacks.len())
    }

    fn load_stack_files(&self, cascade: Cascade) -> Res<Vec<Stack>> {
        let root = &self.settings.git_root;
        let files =
            find_stack_files(root).map_err(|e| format!("failed to find stack HCL files: {e}"))?;
        let mut definitions = Vec::new();
        for file in &files {
            match decode_stack_file(file, root) {
                Ok(def) => definitions.push(def),
                Err(e) => warn(&format!("Failed to parse stack HCL file {file}: {e}")),
            }
        }
        let definitions = filter_reusable(definitions);
        let mut enricher = Enricher {
            git_root: root,
            cascade: self.settings.cascade_dependencies.then_some(cascade),
            bodies: HashMap::new(),
        };
        Ok(definitions
            .iter()
            .map(|def| {
                let mut stack = convert(def, root);
                stack.extra_watch_paths = enricher.watch_paths(def);
                stack
            })
            .collect())
    }

    /// `normalizeModuleDir`: a module reference as a directory relative to
    /// the root.
    ///
    /// Only a trailing `terragrunt.hcl` or `terragrunt.hcl.json` is taken
    /// off, so a `root.hcl` stays in the result, and nothing else is
    /// cleaned: `./app` and `app` are different directories here.
    fn normalize_module_dir(&self, module: &str) -> String {
        let mut dir = module.to_string();
        if paths::is_abs(&dir)
            && let Ok(rel) = paths::rel(&self.settings.git_root, &dir)
        {
            dir = rel;
        }
        let base = paths::base(&dir);
        if base == "terragrunt.hcl" || base == "terragrunt.hcl.json" {
            dir = paths::dir(&dir);
        }
        match dir.strip_suffix('/') {
            Some(trimmed) => trimmed.to_string(),
            None => dir,
        }
    }

    /// `AssignModulesToStacks`
    pub fn assign_modules(&mut self, modules: &[String]) {
        let mut assignments: HashMap<String, Vec<String>> = HashMap::new();
        for stack in &self.stacks {
            for module in modules {
                let dir = self.normalize_module_dir(module);
                if self.module_matches(&dir, stack) {
                    assignments
                        .entry(stack.name.clone())
                        .or_default()
                        .push(dir.clone());
                    self.module_to_stacks
                        .entry(dir)
                        .or_default()
                        .push(stack.name.clone());
                }
            }
        }
        self.stack_to_modules = assignments;
    }

    /// `moduleMatchesStack`
    fn module_matches(&self, module_dir: &str, stack: &Stack) -> bool {
        for member in &stack.modules {
            let member = self.normalize_module_dir(member);
            if module_dir == member || module_dir.starts_with(&format!("{member}/")) {
                return true;
            }
        }
        if stack.include.is_empty() && stack.exclude.is_empty() {
            return false;
        }
        let included =
            stack.include.is_empty() || stack.include.iter().any(|p| matches_glob(module_dir, p));
        included && !stack.exclude.iter().any(|p| matches_glob(module_dir, p))
    }

    /// Whether the config at `module` (relative to the root) is covered by
    /// a stack and must not become a project: it was assigned to a stack,
    /// it lives in a stack file's directory, or it is a unit source.
    pub fn owns(&self, module: &str) -> bool {
        let dir = self.normalize_module_dir(module);
        self.module_to_stacks
            .get(&dir)
            .is_some_and(|s| !s.is_empty())
            || self.is_stack_owned_dir(&dir)
            || self.is_stack_source_dir(&dir)
    }

    /// `IsStackOwnedDir`. A stack file at the root of the repository has
    /// the name `.`, which no other directory starts with: it owns the root
    /// directory alone.
    fn is_stack_owned_dir(&self, dir: &str) -> bool {
        self.stacks.iter().any(|stack| {
            !stack.name.is_empty()
                && !stack.source.is_empty()
                && (dir == stack.name || dir.starts_with(&format!("{}/", stack.name)))
        })
    }

    /// `IsStackSourceDir`
    fn is_stack_source_dir(&self, dir: &str) -> bool {
        self.stacks
            .iter()
            .flat_map(|stack| &stack.unit_sources)
            .any(|source| dir == source || dir.starts_with(&format!("{source}/")))
    }

    /// `findCommonParent`
    fn common_parent(&self, modules: &[String]) -> String {
        let Some((first, rest)) = modules.split_first() else {
            return ".".into();
        };
        let first = self.normalize_module_dir(first);
        let mut common: Vec<&str> = first.split('/').collect();
        for module in rest {
            let dir = self.normalize_module_dir(module);
            let shared = common
                .iter()
                .zip(dir.split('/'))
                .take_while(|(a, b)| **a == *b)
                .count();
            common.truncate(shared);
            if common.is_empty() {
                return ".".into();
            }
        }
        if common.is_empty() || common[0] == "." {
            return ".".into();
        }
        common.join("/")
    }

    /// The projects of all stacks, in discovery order.
    /// `terraform_version(local, dir)` resolves a version as it is resolved
    /// for a regular project in the absolute directory `dir`.
    pub fn projects(&self, terraform_version: &dyn Fn(&str, &str) -> String) -> Vec<Project> {
        self.stacks
            .iter()
            .map(|stack| self.project(stack, terraform_version))
            .collect()
    }

    fn assigned(&self, stack_name: &str) -> &[String] {
        self.stack_to_modules
            .get(stack_name)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// `GenerateStackProject`
    fn project(&self, stack: &Stack, terraform_version: &dyn Fn(&str, &str) -> String) -> Project {
        let s = &self.settings;
        let mut member_dirs = stack.modules.clone();
        member_dirs.extend_from_slice(self.assigned(&stack.name));

        // A stack file's project is its directory. A stack from the
        // definition file has none, so it gets the deepest directory that
        // contains all its modules.
        let stack_dir = if !stack.source.is_empty() {
            paths::dir(&stack.source)
        } else if !member_dirs.is_empty() {
            self.common_parent(&member_dirs)
        } else {
            ".".into()
        };

        let mut watched_dirs = member_dirs;
        watched_dirs.extend_from_slice(&stack.unit_sources);
        for dep_name in &stack.dependencies {
            for other in self.stacks.iter().filter(|o| o.name == *dep_name) {
                watched_dirs.extend_from_slice(&other.modules);
                watched_dirs.extend_from_slice(self.assigned(&other.name));
                watched_dirs.extend_from_slice(&other.unit_sources);
            }
        }

        let clean_root = paths::clean(&s.git_root);
        let abs_stack_dir = paths::join2(&clean_root, &stack_dir);

        // Everything under the stack's directory is watched already. Only
        // what lies outside of it is added, relative to it.
        let outside = |rel: &str| rel != "." && rel.starts_with("..");
        let mut when_modified: Vec<String> = ["*.hcl", "*.tf*", "**/*.hcl", "**/*.tf*"]
            .map(String::from)
            .to_vec();
        for dir in &watched_dirs {
            if let Ok(rel) = paths::rel(&abs_stack_dir, &paths::join2(&clean_root, dir))
                && outside(&rel)
            {
                when_modified.push(format!("{rel}/**/*.hcl"));
                when_modified.push(format!("{rel}/**/*.tf*"));
            }
        }
        for watch_path in &stack.extra_watch_paths {
            if let Ok(rel) = paths::rel(&abs_stack_dir, watch_path)
                && outside(&rel)
            {
                when_modified.push(rel);
            }
        }

        let workflow = if !stack.workflow.is_empty() {
            stack.workflow.clone()
        } else if !s.stack_workflow.is_empty() {
            s.stack_workflow.clone()
        } else {
            s.default_workflow.clone()
        };

        let project_name = NAME_RE.replace_all(&stack.name, "_").into_owned();
        let mut project = Project {
            dir: stack_dir,
            workflow,
            // The name of a stack from the definition file need not be a
            // directory. The lookup of a `.terraform-version` file starts
            // there all the same.
            terraform_version: terraform_version(
                &stack.terraform_version,
                &paths::join2(&s.git_root, &stack.name),
            ),
            terraform_distribution: s.default_terraform_distribution.clone(),
            autoplan_enabled: stack.autoplan || s.autoplan,
            when_modified: Some(unique(when_modified)),
            workspace: stack.workspace.clone(),
            ..Default::default()
        };
        if s.create_project_name {
            project.name = project_name.clone();
        }
        if project.workspace.is_empty() && s.create_workspace {
            project.workspace = project_name;
        }
        // The --apply-requirements default is not applied to stacks.
        if !stack.apply_requirements.is_empty() {
            project.apply_requirements = Some(stack.apply_requirements.clone());
        }
        if stack.execution_order > 0 {
            project.execution_order_group = Some(stack.execution_order);
        }
        // depends_on refers to project names, which only exist when they
        // are generated.
        if s.create_project_name {
            project.depends_on = stack
                .dependencies
                .iter()
                .map(|dep| NAME_RE.replace_all(dep, "_").into_owned())
                .collect();
        }
        project
    }
}

// ---------------------------------------------------------------------------
// Walking the repository
// ---------------------------------------------------------------------------

/// Calls `visit(path, name)` for every file under `root` that is not in one
/// of `SKIPPED_DIRS`, in the order of Go's `filepath.Walk`: the entries of a
/// directory sorted by name, each directory followed by its contents.
/// Symbolic links are not followed.
fn walk_files(root: &str, warn_unreadable: bool, visit: &mut dyn FnMut(&str, &str)) -> Res<()> {
    fn walk_dir(dir: &str, warn_unreadable: bool, visit: &mut dyn FnMut(&str, &str)) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                if warn_unreadable {
                    warn(&format!("Skipping unreadable directory {dir}: {e}"));
                }
                return;
            }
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
            let path = paths::join2(dir, name);
            if !*is_dir {
                visit(&path, name);
            } else if !SKIPPED_DIRS.contains(&name.as_str()) {
                walk_dir(&path, warn_unreadable, visit);
            }
        }
    }

    let root = paths::clean(root);
    let meta = std::fs::symlink_metadata(&root).map_err(|e| format!("lstat {root}: {e}"))?;
    let name = paths::base(&root);
    if !meta.is_dir() {
        visit(&root, &name);
    } else if !SKIPPED_DIRS.contains(&name.as_str()) {
        walk_dir(&root, warn_unreadable, visit);
    }
    Ok(())
}

/// `FindStackHclFiles`
fn find_stack_files(root: &str) -> Res<Vec<String>> {
    let mut files = Vec::new();
    walk_files(root, true, &mut |path, name| {
        if name == STACK_FILE {
            files.push(path.to_string());
        }
    })
    .map_err(|e| format!("failed to search for stack HCL files: {e}"))?;
    Ok(files)
}

// ---------------------------------------------------------------------------
// Stack files
// ---------------------------------------------------------------------------

/// The `source` and `path` of a `unit` or `stack` block. An attribute that
/// is missing, null, or could not be evaluated is `None`.
#[derive(Debug, Default, PartialEq)]
struct BlockRef {
    source: Option<String>,
    path: Option<String>,
}

#[derive(Debug, Default)]
struct Definition {
    file_path: String,
    units: Vec<BlockRef>,
    /// Nested stacks.
    stacks: Vec<BlockRef>,
}

fn attr<'a>(body: &'a Body, name: &str) -> Option<&'a crate::ast::Expr> {
    body.attrs.iter().find(|(k, _)| k == name).map(|(_, e)| e)
}

/// `ParseStackHclFile`
fn decode_stack_file(path: &str, git_root: &str) -> Res<Definition> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("failed to read stack HCL file: {e}"))?;
    decode_stack_text(path, &text, git_root)
}

fn decode_stack_text(path: &str, text: &str, git_root: &str) -> Res<Definition> {
    let body = hclparse::parse(text).map_err(|e| format!("failed to parse stack HCL file: {e}"))?;
    let blocks: Vec<&Block> = body
        .blocks
        .iter()
        .filter(|b| b.kind == "unit" || b.kind == "stack")
        .collect();
    // Both decoding passes of the original insist on exactly one label.
    if let Some(bad) = blocks.iter().find(|b| b.labels.len() != 1) {
        return Err(format!(
            "failed to decode stack HCL file: all {} blocks must have 1 label (name)",
            bad.kind
        ));
    }

    // First with the terragrunt functions. A stack file is evaluated with
    // blank terragrunt options, so functions that start from "the config
    // being processed" start from the current directory, not from the
    // stack file; only filesystem functions are relative to it.
    let dir = paths::dir(path);
    let scope = StackScope::new("", &dir, &dir, git_root);
    let evaluated = |block: &Block, name: &str| -> Res<Option<String>> {
        let Some(expr) = attr(&block.body, name) else {
            return Ok(None);
        };
        match scope.eval(expr)? {
            Value::Null => Ok(None),
            value => value.to_string_lossy().map(Some),
        }
    };
    let full: Res<Vec<BlockRef>> = blocks
        .iter()
        .map(|block| {
            if block.kind == "stack" {
                evaluated(block, "description")?;
            }
            Ok(BlockRef {
                source: evaluated(block, "source")?,
                path: evaluated(block, "path")?,
            })
        })
        .collect();

    // One attribute anywhere in the file that cannot be evaluated (a
    // local, a missing file) and the whole file is read again, keeping
    // only the attributes that are plain strings.
    let refs = full.unwrap_or_else(|_| {
        blocks
            .iter()
            .map(|block| BlockRef {
                source: literal_string(&block.body, "source"),
                path: literal_string(&block.body, "path"),
            })
            .collect()
    });

    let mut def = Definition {
        file_path: path.to_string(),
        ..Default::default()
    };
    for (block, r) in blocks.iter().zip(refs) {
        if block.kind == "unit" {
            def.units.push(r);
        } else {
            def.stacks.push(r);
        }
    }
    Ok(def)
}

/// The attribute `name` if it is a string that needs no evaluation. The
/// original asks for "just the attributes" of the block, which fails when
/// the block has nested blocks: none of its attributes are read then.
fn literal_string(body: &Body, name: &str) -> Option<String> {
    if !body.blocks.is_empty() {
        return None;
    }
    match tg::eval_literal(attr(body, name)?) {
        Ok(Value::Str(s)) => Some(s.to_string()),
        _ => None,
    }
}

fn resolve(path: &str, from_dir: &str) -> String {
    if paths::is_abs(path) {
        paths::clean(path)
    } else {
        paths::join2(from_dir, path)
    }
}

/// `filterReusableStackDefinitions`: drops stack files that another stack
/// uses as a `source`, and stack files below another stack file. Neither
/// is deployed on its own.
fn filter_reusable(definitions: Vec<Definition>) -> Vec<Definition> {
    let dir_of = |def: &Definition| paths::dir(&def.file_path);
    let mut referenced: HashSet<String> = HashSet::new();
    for def in &definitions {
        let from_dir = dir_of(def);
        for r in def.units.iter().chain(&def.stacks) {
            if let Some(source) = &r.source {
                referenced.insert(resolve(source, &from_dir));
            }
        }
    }
    let dirs: HashSet<String> = definitions.iter().map(dir_of).collect();
    let nested = |dir: &str| {
        let mut dir = dir.to_string();
        loop {
            let parent = paths::dir(&dir);
            if parent == dir {
                return false;
            }
            if dirs.contains(&parent) {
                return true;
            }
            dir = parent;
        }
    };
    definitions
        .into_iter()
        .filter(|def| {
            let dir = dir_of(def);
            !referenced.contains(&dir) && !nested(&dir)
        })
        .collect()
}

fn push_unique(list: &mut Vec<String>, entry: String) {
    if !list.contains(&entry) {
        list.push(entry);
    }
}

/// `ConvertStackHclToStacks`, for one stack file.
fn convert(def: &Definition, git_root: &str) -> Stack {
    let clean_root = paths::clean(git_root);
    let inside_repo = |abs: &str| -> Option<String> {
        paths::rel(&clean_root, abs)
            .ok()
            .filter(|rel| rel != ".." && !rel.starts_with("../"))
    };
    let stack_dir = paths::dir(&def.file_path);
    let mut stack = Stack {
        name: paths::rel(&clean_root, &stack_dir).unwrap_or_else(|_| stack_dir.clone()),
        source: paths::rel(&clean_root, &def.file_path).unwrap_or_else(|_| def.file_path.clone()),
        ..Default::default()
    };
    for r in def.units.iter().chain(&def.stacks) {
        // A unit that exists on disk is a member of the stack.
        if let Some(path) = &r.path {
            let unit_dir = paths::join2(&stack_dir, path);
            if std::fs::metadata(paths::join2(&unit_dir, "terragrunt.hcl")).is_ok()
                && let Some(rel) = inside_repo(&unit_dir)
            {
                push_unique(&mut stack.modules, rel);
            }
        }
        // A source is watched when it is a directory in the repository.
        // Remote sources never are.
        if let Some(source) = &r.source {
            let source_dir = resolve(source, &stack_dir);
            if std::fs::metadata(&source_dir).is_ok_and(|m| m.is_dir())
                && let Some(rel) = inside_repo(&source_dir)
            {
                push_unique(&mut stack.unit_sources, rel);
            }
        }
    }
    stack
}

// ---------------------------------------------------------------------------
// What the units of a stack watch
// ---------------------------------------------------------------------------

/// `anchoredUnitWatchPaths`
#[derive(Default)]
struct UnitPaths {
    /// The files of the include chain.
    includes: Vec<String>,
    /// The directories that `dependency` blocks point at.
    deps: Vec<String>,
    /// Local terraform module directories.
    tf_dirs: Vec<String>,
}

struct Enricher<'a> {
    git_root: &'a str,
    /// `None` with `--cascade-dependencies=false`.
    cascade: Option<Cascade<'a>>,
    /// Parsed unit configs. A root config is read once per unit otherwise.
    bodies: HashMap<String, Option<Rc<Body>>>,
}

impl Enricher<'_> {
    fn body(&mut self, path: &str) -> Option<Rc<Body>> {
        if let Some(cached) = self.bodies.get(path) {
            return cached.clone();
        }
        let parsed = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| hclparse::parse(&text).ok())
            .map(Rc::new);
        self.bodies.insert(path.to_string(), parsed.clone());
        parsed
    }

    /// `parseAnchoredUnitConfig`: reads `source_file` as if it were at
    /// `anchor_file`, where `terragrunt stack generate` will put it, and
    /// follows its includes with the same anchor.
    ///
    /// Each attribute is evaluated on its own. One that needs more than
    /// functions (a local, say) is skipped.
    fn read_anchored(
        &mut self,
        source_file: &str,
        anchor_file: &str,
        scope: &StackScope,
        seen: &mut HashSet<String>,
        out: &mut UnitPaths,
    ) {
        if !seen.insert(source_file.to_string()) {
            return;
        }
        let Some(body) = self.body(source_file) else {
            return;
        };
        let wanted = |kind: &str| matches!(kind, "include" | "dependency" | "terraform");
        // The original asks for these blocks with their label counts: an
        // unlabelled include, or a labelled terraform block, and nothing
        // in the file is read.
        let well_formed = body.blocks.iter().all(|b| match b.kind.as_str() {
            "include" | "dependency" => b.labels.len() == 1,
            "terraform" => b.labels.is_empty(),
            _ => true,
        });
        if !well_formed {
            return;
        }
        let anchor_dir = paths::dir(anchor_file);
        let string_attr = |block: &Block, name: &str| -> Option<String> {
            // As in `literal_string`: no attributes from a block that has
            // nested blocks, such as a terraform block with
            // extra_arguments.
            if !block.body.blocks.is_empty() {
                return None;
            }
            let expr = attr(&block.body, name)?;
            if let Ok(Value::Str(s)) = scope.eval(expr) {
                return Some(s.to_string());
            }
            match tg::eval_literal(expr) {
                Ok(Value::Str(s)) => Some(s.to_string()),
                _ => None,
            }
        };
        for block in body.blocks.iter().filter(|b| wanted(&b.kind)) {
            match block.kind.as_str() {
                "include" => {
                    if let Some(path) = string_attr(block, "path") {
                        let include_file = resolve(&path, &anchor_dir);
                        if std::fs::metadata(&include_file).is_ok() {
                            out.includes.push(include_file.clone());
                            self.read_anchored(&include_file, anchor_file, scope, seen, out);
                        }
                    }
                }
                "dependency" => {
                    if let Some(config_path) = string_attr(block, "config_path") {
                        out.deps.push(resolve(&config_path, &anchor_dir));
                    }
                }
                _ => {
                    if let Some(source) = string_attr(block, "source") {
                        let source_dir = resolve(&source, &anchor_dir);
                        if std::fs::metadata(&source_dir).is_ok_and(|m| m.is_dir()) {
                            out.tf_dirs.push(source_dir);
                        }
                    }
                }
            }
        }
    }

    /// `EnrichStackWithUnitDetails`: what the stack's units would watch if
    /// they were projects, as absolute paths.
    ///
    ///   - their include chains,
    ///   - their dependencies outside the stack and, when cascading, what
    ///     those depend on (terragrunt orders the units of one stack
    ///     itself),
    ///   - their local terraform module sources.
    fn watch_paths(&mut self, def: &Definition) -> Vec<String> {
        let stack_dir = paths::dir(&def.file_path);
        let unit_dirs: HashSet<String> = def
            .units
            .iter()
            .filter_map(|unit| unit.path.as_ref())
            .map(|path| paths::join2(&stack_dir, path))
            .collect();
        let mut extra: Vec<String> = Vec::new();

        // The declared units: read where they were generated if that
        // exists, otherwise in the directory they are generated from.
        for unit in &def.units {
            let Some(path) = &unit.path else {
                continue;
            };
            let anchor_file = paths::join(&[&stack_dir, path, "terragrunt.hcl"]);
            let mut config_file = anchor_file.clone();
            if std::fs::metadata(&config_file).is_err() {
                let Some(source) = &unit.source else {
                    continue;
                };
                config_file = paths::join2(&resolve(source, &stack_dir), "terragrunt.hcl");
                if std::fs::metadata(&config_file).is_err() {
                    continue;
                }
            }
            self.unit_watch_paths(&config_file, &anchor_file, &unit_dirs, &mut extra);
        }

        // Every other config under the stack's directory is planned with
        // the stack as well, and gets no project of its own.
        let mut others = Vec::new();
        let _ = walk_files(&stack_dir, false, &mut |path, name| {
            if name == "terragrunt.hcl" && !unit_dirs.contains(&paths::dir(path)) {
                others.push(path.to_string());
            }
        });
        for path in &others {
            self.unit_watch_paths(path, path, &unit_dirs, &mut extra);
        }
        extra
    }

    fn unit_watch_paths(
        &mut self,
        config_file: &str,
        anchor_file: &str,
        unit_dirs: &HashSet<String>,
        extra: &mut Vec<String>,
    ) {
        let anchor_dir = paths::dir(anchor_file);
        let scope = StackScope::new(anchor_file, &anchor_dir, &anchor_dir, self.git_root);
        let mut found = UnitPaths::default();
        self.read_anchored(
            config_file,
            anchor_file,
            &scope,
            &mut HashSet::new(),
            &mut found,
        );
        for include_file in found.includes {
            push_unique(extra, include_file);
        }
        for tf_dir in &found.tf_dirs {
            push_unique(extra, paths::join2(tf_dir, "*.tf*"));
        }
        for dep_dir in &found.deps {
            if unit_dirs.contains(dep_dir) {
                continue;
            }
            let dep_file = paths::join2(dep_dir, "terragrunt.hcl");
            push_unique(extra, dep_file.clone());
            let Some(cascade) = self.cascade else {
                continue;
            };
            if std::fs::metadata(&dep_file).is_err() {
                continue;
            }
            if let Some(cascaded) = cascade(&dep_file) {
                for dep in cascaded.iter().filter(|d| paths::is_abs(d)) {
                    push_unique(extra, dep.clone());
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The definition file
// ---------------------------------------------------------------------------

/// `ParseStackDefinitionFile` and `ConvertExternalStacksToStacks`.
fn load_definition_file(path: &str) -> Res<Vec<Stack>> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("stack definition file not found: {path}")
        } else {
            format!("failed to read stack definition file: {e}")
        }
    })?;
    parse_definition(&text)
}

/// The value of `name` in a mapping, the way `encoding/json` finds a
/// struct field: ignoring case, and with null meaning "not set". (The
/// original converts the YAML to JSON first, with sorted keys, so the last
/// of several spellings wins.)
fn field<'a>(map: &'a [(String, Y)], name: &str) -> Option<&'a Y> {
    map.iter()
        .filter(|(k, v)| k.eq_ignore_ascii_case(name) && *v != Y::Null)
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, v)| v)
}

fn y_map<'a>(y: &'a Y, what: &str) -> Res<&'a [(String, Y)]> {
    match y {
        Y::Map(entries) => Ok(entries),
        Y::Null => Ok(&[]),
        _ => Err(format!("cannot unmarshal {what} into an object")),
    }
}

/// A string field. The original's YAML reader turns a number or a bool
/// into a string when the field it is for is one.
fn y_string(y: Option<&Y>, what: &str) -> Res<String> {
    match y {
        None | Some(Y::Null) => Ok(String::new()),
        Some(Y::Str(s)) => Ok(s.clone()),
        Some(Y::Int(i)) => Ok(i.to_string()),
        Some(Y::Bool(b)) => Ok(b.to_string()),
        Some(Y::Float(f)) => Ok((*f as f32).to_string()),
        Some(_) => Err(format!("cannot unmarshal {what} into a string")),
    }
}

fn y_strings(y: Option<&Y>, what: &str) -> Res<Vec<String>> {
    match y {
        None | Some(Y::Null) => Ok(Vec::new()),
        Some(Y::Seq(items)) => items.iter().map(|i| y_string(Some(i), what)).collect(),
        Some(_) => Err(format!("cannot unmarshal {what} into a list")),
    }
}

fn y_bool(y: Option<&Y>, what: &str) -> Res<bool> {
    match y {
        None | Some(Y::Null) => Ok(false),
        Some(Y::Bool(b)) => Ok(*b),
        // The original reads YAML 1.1, where these words are booleans
        // too. This reader hands them over as strings, and cannot tell
        // whether they were quoted; unquoted is by far the likelier.
        Some(Y::Str(s))
            if matches!(
                s.as_str(),
                "y" | "Y" | "yes" | "Yes" | "YES" | "on" | "On" | "ON" | "True" | "TRUE"
            ) =>
        {
            Ok(true)
        }
        Some(Y::Str(s))
            if matches!(
                s.as_str(),
                "n" | "N" | "no" | "No" | "NO" | "off" | "Off" | "OFF" | "False" | "FALSE"
            ) =>
        {
            Ok(false)
        }
        Some(_) => Err(format!("cannot unmarshal {what} into a bool")),
    }
}

fn y_int(y: Option<&Y>, what: &str) -> Res<i64> {
    match y {
        None | Some(Y::Null) => Ok(0),
        Some(Y::Int(i)) => Ok(*i),
        Some(Y::Float(f)) if f.fract() == 0.0 && f.abs() < 1e15 => Ok(*f as i64),
        Some(_) => Err(format!("cannot unmarshal {what} into an int")),
    }
}

fn parse_definition(text: &str) -> Res<Vec<Stack>> {
    let failed = |e: String| format!("failed to parse stack definition file: {e}");
    let invalid = |e: String| format!("invalid stack definition: {e}");
    let doc = yaml::parse(text).map_err(failed)?;
    let top = y_map(&doc, "the document").map_err(failed)?;
    let version = y_int(field(top, "version"), "version").map_err(failed)?;
    let entries: &[Y] = match field(top, "stacks") {
        None => &[],
        Some(Y::Seq(items)) => items,
        Some(_) => return Err(failed("cannot unmarshal stacks into a list".into())),
    };

    let mut stacks = Vec::with_capacity(entries.len());
    for entry in entries {
        let m = y_map(entry, "a stack").map_err(failed)?;
        let atlantis = match field(m, "atlantis") {
            Some(a) => y_map(a, "atlantis").map_err(failed)?,
            None => &[],
        };
        let stack = (|| -> Res<Stack> {
            // `description` is read (so a wrong type is an error) but not
            // used for anything.
            y_string(field(m, "description"), "description")?;
            Ok(Stack {
                name: y_string(field(m, "name"), "name")?,
                modules: y_strings(field(m, "modules"), "modules")?,
                include: y_strings(field(m, "include"), "include")?,
                exclude: y_strings(field(m, "exclude"), "exclude")?,
                dependencies: y_strings(field(m, "depends_on"), "depends_on")?,
                workflow: y_string(field(atlantis, "workflow"), "workflow")?,
                autoplan: y_bool(field(atlantis, "autoplan"), "autoplan")?,
                apply_requirements: y_strings(
                    field(atlantis, "apply_requirements"),
                    "apply_requirements",
                )?,
                workspace: y_string(field(atlantis, "workspace"), "workspace")?,
                terraform_version: y_string(
                    field(atlantis, "terraform_version"),
                    "terraform_version",
                )?,
                execution_order: y_int(
                    field(atlantis, "execution_order_group"),
                    "execution_order_group",
                )?,
                ..Default::default()
            })
        })()
        .map_err(failed)?;
        stacks.push(stack);
    }

    // `ValidateStackDefinition`
    if version != 1 {
        return Err(invalid(format!(
            "unsupported stack definition version: {version} (expected 1)"
        )));
    }
    if stacks.is_empty() {
        return Err(invalid("no stacks defined".into()));
    }
    let mut names = HashSet::new();
    for (i, stack) in stacks.iter().enumerate() {
        if stack.name.is_empty() {
            return Err(invalid(format!("stack at index {i} has no name")));
        }
        if !names.insert(stack.name.as_str()) {
            return Err(invalid(format!("duplicate stack name: {}", stack.name)));
        }
        if stack.include.is_empty() && stack.modules.is_empty() {
            return Err(invalid(format!(
                "stack '{}' must specify either 'include' patterns or 'modules' list",
                stack.name
            )));
        }
        if stack.include.iter().any(String::is_empty) {
            return Err(invalid(format!(
                "stack '{}' has empty include pattern",
                stack.name
            )));
        }
    }
    Ok(stacks)
}

// ---------------------------------------------------------------------------
// Glob patterns of the definition file
// ---------------------------------------------------------------------------

/// `matchGlobPattern`. This is not the usual meaning of `**`: a pattern
/// with exactly one `**` matches every path that is under what precedes it
/// and that ends with what follows it, as plain strings. `a/**/b` matches
/// `a/x/cb`. Any other pattern is matched as `filepath.Match` does, where
/// `*` stays within one path segment.
fn matches_glob(path: &str, pattern: &str) -> bool {
    if pattern.contains("**") {
        let parts: Vec<&str> = pattern.split("**").collect();
        if parts.len() == 2 {
            let prefix = parts[0].strip_suffix('/').unwrap_or(parts[0]);
            let suffix = parts[1].strip_prefix('/').unwrap_or(parts[1]);
            if !prefix.is_empty() && path != prefix && !path.starts_with(&format!("{prefix}/")) {
                return false;
            }
            return suffix.is_empty() || path.ends_with(suffix);
        }
    }
    match go_match(pattern.as_bytes(), path.as_bytes()) {
        Ok(matched) => matched,
        Err(()) => {
            warn(&format!(
                "Invalid glob pattern '{pattern}': syntax error in pattern"
            ));
            false
        }
    }
}

/// `filepath.Match` on Unix, followed step by step: `*` and `?` do not
/// match `/`, `[^a-c]` negates, and a backslash escapes. `Err` is a
/// malformed pattern.
fn go_match(mut pattern: &[u8], mut name: &[u8]) -> Result<bool, ()> {
    'pattern: while !pattern.is_empty() {
        let (star, chunk, rest) = scan_chunk(pattern);
        pattern = rest;
        if star && chunk.is_empty() {
            return Ok(!name.contains(&b'/'));
        }
        if let Some(t) = match_chunk(chunk, name)?
            && (t.is_empty() || !pattern.is_empty())
        {
            name = t;
            continue;
        }
        if star {
            let mut i = 0;
            while i < name.len() && name[i] != b'/' {
                if let Some(t) = match_chunk(chunk, &name[i + 1..])? {
                    if pattern.is_empty() && !t.is_empty() {
                        i += 1;
                        continue;
                    }
                    name = t;
                    continue 'pattern;
                }
                i += 1;
            }
        }
        // The rest of the pattern still has to be well formed.
        while !pattern.is_empty() {
            let (_, chunk, rest) = scan_chunk(pattern);
            pattern = rest;
            match_chunk(chunk, b"")?;
        }
        return Ok(false);
    }
    Ok(name.is_empty())
}

/// Splits off the leading stars and the text up to the next star that is
/// not inside a character class.
fn scan_chunk(mut pattern: &[u8]) -> (bool, &[u8], &[u8]) {
    let mut star = false;
    while pattern.first() == Some(&b'*') {
        pattern = &pattern[1..];
        star = true;
    }
    let mut in_range = false;
    let mut i = 0;
    while i < pattern.len() {
        match pattern[i] {
            b'\\' if i + 1 < pattern.len() => i += 1,
            b'[' => in_range = true,
            b']' => in_range = false,
            b'*' if !in_range => break,
            _ => {}
        }
        i += 1;
    }
    (star, &pattern[..i], &pattern[i..])
}

fn decode_char(bytes: &[u8]) -> (char, usize) {
    for len in 1..=bytes.len().min(4) {
        if let Ok(text) = std::str::from_utf8(&bytes[..len])
            && let Some(c) = text.chars().next()
        {
            return (c, len);
        }
    }
    (char::REPLACEMENT_CHARACTER, bytes.len().min(1))
}

/// Matches `chunk` (which has no star outside a class) at the start of
/// `s`. Returns what is left of `s`. After a mismatch the chunk is still
/// read to the end, to report a malformed pattern.
fn match_chunk<'a>(mut chunk: &[u8], mut s: &'a [u8]) -> Result<Option<&'a [u8]>, ()> {
    let mut failed = false;
    while !chunk.is_empty() {
        if !failed && s.is_empty() {
            failed = true;
        }
        match chunk[0] {
            b'[' => {
                let mut current = '\0';
                if !failed {
                    let (c, n) = decode_char(s);
                    current = c;
                    s = &s[n..];
                }
                chunk = &chunk[1..];
                let negated = chunk.first() == Some(&b'^');
                if negated {
                    chunk = &chunk[1..];
                }
                let mut matched = false;
                let mut ranges = 0;
                loop {
                    if chunk.first() == Some(&b']') && ranges > 0 {
                        chunk = &chunk[1..];
                        break;
                    }
                    let (lo, rest) = class_char(chunk)?;
                    chunk = rest;
                    let mut hi = lo;
                    if chunk[0] == b'-' {
                        let (h, rest) = class_char(&chunk[1..])?;
                        hi = h;
                        chunk = rest;
                    }
                    if lo <= current && current <= hi {
                        matched = true;
                    }
                    ranges += 1;
                }
                if matched == negated {
                    failed = true;
                }
            }
            b'?' => {
                if !failed {
                    if s[0] == b'/' {
                        failed = true;
                    }
                    let (_, n) = decode_char(s);
                    s = &s[n..];
                }
                chunk = &chunk[1..];
            }
            first => {
                if first == b'\\' {
                    chunk = &chunk[1..];
                    if chunk.is_empty() {
                        return Err(());
                    }
                }
                if !failed {
                    if chunk[0] != s[0] {
                        failed = true;
                    }
                    s = &s[1..];
                }
                chunk = &chunk[1..];
            }
        }
    }
    Ok(if failed { None } else { Some(s) })
}

/// One character of a character class, which must not be the last thing
/// in the pattern.
fn class_char(mut chunk: &[u8]) -> Result<(char, &[u8]), ()> {
    if chunk.is_empty() || chunk[0] == b'-' || chunk[0] == b']' {
        return Err(());
    }
    if chunk[0] == b'\\' {
        chunk = &chunk[1..];
        if chunk.is_empty() {
            return Err(());
        }
    }
    let (c, n) = decode_char(chunk);
    let rest = &chunk[n..];
    if rest.is_empty() || (c == char::REPLACEMENT_CHARACTER && n == 1) {
        return Err(());
    }
    Ok((c, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glob(pattern: &str, name: &str) -> Result<bool, ()> {
        go_match(pattern.as_bytes(), name.as_bytes())
    }

    #[test]
    fn go_match_follows_filepath_match() {
        // From the table in Go's path/filepath tests.
        for (pattern, name, want) in [
            ("abc", "abc", Ok(true)),
            ("*", "abc", Ok(true)),
            ("*c", "abc", Ok(true)),
            ("a*", "a", Ok(true)),
            ("a*", "abc", Ok(true)),
            ("a*", "ab/c", Ok(false)),
            ("a*/b", "abc/b", Ok(true)),
            ("a*/b", "a/c/b", Ok(false)),
            ("a*b*c*d*e*/f", "axbxcxdxe/f", Ok(true)),
            ("a*b*c*d*e*/f", "axbxcxdxexxx/f", Ok(true)),
            ("a*b*c*d*e*/f", "axbxcxdxe/xxx/f", Ok(false)),
            ("a*b?c*x", "abxbbxdbxebxczzx", Ok(true)),
            ("a*b?c*x", "abxbbxdbxebxczzy", Ok(false)),
            ("ab[c]", "abc", Ok(true)),
            ("ab[b-d]", "abc", Ok(true)),
            ("ab[e-g]", "abc", Ok(false)),
            ("ab[^c]", "abc", Ok(false)),
            ("ab[^b-d]", "abc", Ok(false)),
            ("ab[^e-g]", "abc", Ok(true)),
            ("a\\*b", "a*b", Ok(true)),
            ("a\\*b", "ab", Ok(false)),
            ("a?b", "a☺b", Ok(true)),
            ("a[^a]b", "a☺b", Ok(true)),
            ("a???b", "a☺b", Ok(false)),
            ("a?b", "a/b", Ok(false)),
            ("a*b", "a/b", Ok(false)),
            ("[\\]a]", "]", Ok(true)),
            ("[\\-]", "-", Ok(true)),
            ("[x\\-]", "z", Ok(false)),
            ("[]a]", "]", Err(())),
            ("[-]", "-", Err(())),
            ("[a-b-c]", "a", Err(())),
            ("[", "a", Err(())),
            ("[^", "a", Err(())),
            ("[^bc", "a", Err(())),
            ("a[", "a", Err(())),
            ("a[", "ab", Err(())),
            ("a[", "x", Err(())),
            ("a/b[", "x", Err(())),
            ("*x", "xxx", Ok(true)),
        ] {
            assert_eq!(glob(pattern, name), want, "{pattern} against {name}");
        }
    }

    #[test]
    fn double_star_is_a_prefix_and_a_suffix() {
        assert!(matches_glob("environments/prod/app", "environments/**"));
        assert!(matches_glob("environments", "environments/**"));
        assert!(!matches_glob("environments-old/app", "environments/**"));
        assert!(matches_glob("a/x/y/b", "a/**/b"));
        // Not a segment match: only the end of the string counts.
        assert!(matches_glob("a/x/cb", "a/**/b"));
        assert!(matches_glob("anything/at/all", "**"));
        assert!(matches_glob("live/prod/vpc", "**/vpc"));
        // With two of them the pattern goes to filepath.Match, where `**`
        // is the same as `*`.
        assert!(matches_glob("a/b/c/d/e", "a/**/c/**/e"));
        assert!(!matches_glob("a/b/x/c/d/e", "a/**/c/**/e"));
        assert!(matches_glob("shared/vpc", "shared/*"));
        assert!(!matches_glob("shared/vpc/sub", "shared/*"));
    }

    fn manager(stacks: Vec<Stack>) -> Manager {
        let mut m = Manager::new(Settings {
            git_root: "/repo/".into(),
            ..Default::default()
        });
        m.stacks = stacks;
        m
    }

    #[test]
    fn module_dirs_are_normalised_like_the_original() {
        let m = manager(vec![]);
        assert_eq!(
            m.normalize_module_dir("live/vpc/terragrunt.hcl"),
            "live/vpc"
        );
        assert_eq!(
            m.normalize_module_dir("/repo/live/vpc/terragrunt.hcl.json"),
            "live/vpc"
        );
        assert_eq!(m.normalize_module_dir("terragrunt.hcl"), ".");
        assert_eq!(m.normalize_module_dir("live/root.hcl"), "live/root.hcl");
        assert_eq!(m.normalize_module_dir("live/vpc/"), "live/vpc");
        assert_eq!(m.normalize_module_dir("./live/vpc"), "./live/vpc");
    }

    #[test]
    fn common_parent_of_modules() {
        let m = manager(vec![]);
        let dirs = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            m.common_parent(&dirs(&["env/prod/a", "env/prod/b"])),
            "env/prod"
        );
        assert_eq!(
            m.common_parent(&dirs(&["env/prod/a", "env/stage/b"])),
            "env"
        );
        assert_eq!(m.common_parent(&dirs(&["a", "b"])), ".");
        assert_eq!(m.common_parent(&dirs(&["a/b"])), "a/b");
        assert_eq!(m.common_parent(&[]), ".");
    }

    #[test]
    fn ownership() {
        let mut m = manager(vec![
            Stack {
                name: "live/prod".into(),
                source: "live/prod/terragrunt.stack.hcl".into(),
                unit_sources: vec!["units/vpc".into()],
                ..Default::default()
            },
            Stack {
                name: "named".into(),
                modules: vec!["apps/a".into()],
                include: vec!["shared/*".into()],
                exclude: vec!["shared/skip".into()],
                ..Default::default()
            },
        ]);
        let modules: Vec<String> = [
            "apps/a/terragrunt.hcl",
            "apps/a/nested/terragrunt.hcl",
            "apps/b/terragrunt.hcl",
            "shared/x/terragrunt.hcl",
            "shared/skip/terragrunt.hcl",
        ]
        .map(String::from)
        .to_vec();
        m.assign_modules(&modules);
        assert_eq!(m.assigned("named"), ["apps/a", "apps/a/nested", "shared/x"]);
        assert!(m.owns("apps/a/terragrunt.hcl"));
        assert!(!m.owns("apps/b/terragrunt.hcl"));
        assert!(!m.owns("shared/skip/terragrunt.hcl"));
        // In the stack file's directory, and a unit source.
        assert!(m.owns("live/prod/extra/terragrunt.hcl"));
        assert!(!m.owns("live/production/terragrunt.hcl"));
        assert!(m.owns("units/vpc/terragrunt.hcl"));
        assert!(!m.owns("units/db/terragrunt.hcl"));
        // A definition-file stack owns nothing by its name.
        assert!(!m.owns("named/terragrunt.hcl"));
    }

    #[test]
    fn stack_file_attributes() {
        let def = decode_stack_text(
            "/repo/live/terragrunt.stack.hcl",
            r#"
unit "vpc" {
  source = "${get_repo_root()}/units/${get_path_from_repo_root()}"
  path   = "vpc"
  values = { a = 1 }
}
stack "nested" {
  source = "../catalog"
  path   = 7
}
"#,
            "/repo/",
        )
        .unwrap();
        assert_eq!(def.units[0].source.as_deref(), Some("/repo/units/live"));
        assert_eq!(def.units[0].path.as_deref(), Some("vpc"));
        assert_eq!(def.stacks[0].source.as_deref(), Some("../catalog"));
        assert_eq!(def.stacks[0].path.as_deref(), Some("7"));
    }

    #[test]
    fn stack_file_falls_back_to_plain_strings() {
        // `local.x` cannot be evaluated, so nothing in the file is: the
        // function call is dropped too, and so is the number.
        let def = decode_stack_text(
            "/repo/live/terragrunt.stack.hcl",
            r#"
locals {
  x = "units"
}
unit "a" {
  source = local.x
  path   = "a"
}
unit "b" {
  source = "${get_repo_root()}/units/b"
  path   = 7
}
unit "c" {
  source = "../${"units"}/c"
  path   = "c"
}
"#,
            "/repo/",
        )
        .unwrap();
        assert_eq!(
            def.units[0],
            BlockRef {
                source: None,
                path: Some("a".into())
            }
        );
        assert_eq!(
            def.units[1],
            BlockRef {
                source: None,
                path: None
            }
        );
        assert_eq!(
            def.units[2],
            BlockRef {
                source: Some("../units/c".into()),
                path: Some("c".into())
            }
        );
        assert!(
            decode_stack_text("/repo/x/terragrunt.stack.hcl", "unit {\n}\n", "/repo/").is_err()
        );
    }

    #[test]
    fn reusable_and_nested_stack_files_are_dropped() {
        let def = |file: &str, source: Option<&str>| Definition {
            file_path: file.into(),
            units: vec![],
            stacks: vec![BlockRef {
                source: source.map(String::from),
                path: None,
            }],
        };
        let kept = filter_reusable(vec![
            def("/repo/catalog/mini/terragrunt.stack.hcl", None),
            def(
                "/repo/live/prod/terragrunt.stack.hcl",
                Some("../../catalog/mini"),
            ),
            def("/repo/live/prod/inner/deep/terragrunt.stack.hcl", None),
            def("/repo/live/stage/terragrunt.stack.hcl", None),
        ]);
        let files: Vec<&str> = kept.iter().map(|d| d.file_path.as_str()).collect();
        assert_eq!(
            files,
            [
                "/repo/live/prod/terragrunt.stack.hcl",
                "/repo/live/stage/terragrunt.stack.hcl"
            ]
        );
    }

    #[test]
    fn definition_file() {
        let stacks = parse_definition(
            r#"
version: 1
stacks:
  - name: networking
    modules: [shared/vpc]
    atlantis:
      workflow: net
      autoplan: true
      apply_requirements: [approved]
      execution_order_group: 2
      terraform_version: 1.5
  - Name: apps
    include: ["environments/**"]
    exclude: ["environments/dev/**"]
    depends_on: [networking]
"#,
        )
        .unwrap();
        assert_eq!(stacks.len(), 2);
        assert_eq!(stacks[0].name, "networking");
        assert_eq!(stacks[0].modules, ["shared/vpc"]);
        assert_eq!(stacks[0].workflow, "net");
        assert!(stacks[0].autoplan);
        assert_eq!(stacks[0].apply_requirements, ["approved"]);
        assert_eq!(stacks[0].execution_order, 2);
        assert_eq!(stacks[0].terraform_version, "1.5");
        assert_eq!(stacks[1].name, "apps");
        assert_eq!(stacks[1].dependencies, ["networking"]);

        // JSON is YAML.
        let json = r#"{"version": 1, "stacks": [{"name": "a", "modules": ["x"]}]}"#;
        assert_eq!(parse_definition(json).unwrap()[0].name, "a");

        for (text, error) in [
            (
                "version: 2\nstacks:\n- name: a\n  modules: [x]\n",
                "unsupported stack definition version: 2",
            ),
            ("version: 1\n", "no stacks defined"),
            (
                "version: 1\nstacks:\n- modules: [x]\n",
                "stack at index 0 has no name",
            ),
            (
                "version: 1\nstacks:\n- name: a\n  modules: [x]\n- name: a\n  modules: [y]\n",
                "duplicate stack name: a",
            ),
            ("version: 1\nstacks:\n- name: a\n", "must specify either"),
            (
                "version: 1\nstacks:\n- name: a\n  include: ['']\n",
                "empty include pattern",
            ),
            (
                "version: 1\nstacks:\n- name: a\n  modules: x\n",
                "failed to parse",
            ),
            ("version: one\nstacks: []\n", "failed to parse"),
        ] {
            let got = parse_definition(text).unwrap_err();
            assert!(got.contains(error), "{text:?}: {got}");
        }
    }

    #[test]
    fn stack_project() {
        let mut m = Manager::new(Settings {
            git_root: "/repo/".into(),
            stack_workflow: "stack-wf".into(),
            default_workflow: "wf".into(),
            create_project_name: true,
            create_workspace: true,
            ..Default::default()
        });
        m.stacks = vec![
            Stack {
                name: "live/prod".into(),
                source: "live/prod/terragrunt.stack.hcl".into(),
                modules: vec!["live/prod/vpc".into()],
                unit_sources: vec!["units/vpc".into()],
                extra_watch_paths: vec![
                    "/repo/root.hcl".into(),
                    "/repo/live/prod/inside.hcl".into(),
                    "/repo/modules/vpc/*.tf*".into(),
                ],
                ..Default::default()
            },
            Stack {
                name: "my apps".into(),
                modules: vec!["apps/a".into(), "apps/b".into()],
                dependencies: vec!["live/prod".into()],
                workflow: "own".into(),
                execution_order: 3,
                ..Default::default()
            },
        ];
        let projects = m.projects(&|local, _| local.to_string());
        let watched = |p: &Project| p.when_modified.clone().unwrap();
        assert_eq!(projects[0].dir, "live/prod");
        assert_eq!(projects[0].name, "live_prod");
        assert_eq!(projects[0].workspace, "live_prod");
        assert_eq!(projects[0].workflow, "stack-wf");
        assert_eq!(
            watched(&projects[0]),
            [
                "*.hcl",
                "*.tf*",
                "**/*.hcl",
                "**/*.tf*",
                "../../units/vpc/**/*.hcl",
                "../../units/vpc/**/*.tf*",
                "../../root.hcl",
                "../../modules/vpc/*.tf*",
            ]
        );
        assert_eq!(projects[1].dir, "apps");
        assert_eq!(projects[1].name, "my_apps");
        assert_eq!(projects[1].workflow, "own");
        assert_eq!(projects[1].execution_order_group, Some(3));
        assert_eq!(projects[1].depends_on, ["live_prod"]);
        // The stack it depends on is watched too.
        assert_eq!(
            watched(&projects[1])[4..],
            [
                "../live/prod/vpc/**/*.hcl",
                "../live/prod/vpc/**/*.tf*",
                "../units/vpc/**/*.hcl",
                "../units/vpc/**/*.tf*",
            ]
        );
    }
}
