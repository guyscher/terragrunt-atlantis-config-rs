//! Terragrunt configuration semantics: include resolution, locals
//! evaluation, the partial parse the generator relies on, and the
//! terragrunt-specific functions.
//!
//! The original tool re-parses and re-evaluates the same files several
//! times per project. Here every file is parsed once, and every evaluation
//! whose inputs are fully described by its key is computed once.

use crate::ast::Expr;
use crate::eval::{Eval, Host};
use crate::parse::{self, AttrBlock, FieldNeed, ParsedFile};
use crate::paths;
use crate::value::{Res, Value};
use dashmap::DashMap;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, OnceLock};

const MAX_FOLDERS_TO_CHECK: usize = 100;
const MAX_LOCALS_ITERATIONS: usize = 1000;

thread_local! {
    /// Set when `get_original_terragrunt_dir()` is called, which makes the
    /// evaluation in progress depend on who started it.
    static ORIGINAL_USED: Cell<bool> = const { Cell::new(false) };
    /// Files currently being read with `read_terragrunt_config` on this
    /// thread, to turn a cycle into an error instead of a hang.
    static READ_STACK: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

type Memo<T> = Arc<OnceLock<Res<T>>>;
type BaseKey = (String, String, String, String);

#[derive(Default)]
pub struct Engine {
    pub env: HashMap<String, String>,
    files: DashMap<String, Memo<Arc<ParsedFile>>>,
    exists: DashMap<String, bool>,
    dirs: DashMap<String, bool>,
    values: DashMap<String, Option<Value>>,
    bases: DashMap<BaseKey, Memo<Arc<Base>>>,
    partials: DashMap<BaseKey, Memo<Arc<Partial>>>,
    read_configs: DashMap<String, Memo<Value>>,
    commands: DashMap<String, Memo<String>>,
    git_roots: DashMap<String, Res<String>>,
    templates: DashMap<String, Memo<Arc<Expr>>>,
}

static ENGINE: LazyLock<Engine> = LazyLock::new(|| Engine {
    env: std::env::vars().collect(),
    ..Default::default()
});

pub fn engine() -> &'static Engine {
    &ENGINE
}

/// Whether configs may run commands while the config is generated
/// (`--allow-config-command-execution`). Off by default: generation runs
/// on unreviewed pull requests, with the credentials of whatever runs it.
static ALLOW_COMMANDS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn allow_command_execution(allow: bool) {
    ALLOW_COMMANDS.store(allow, std::sync::atomic::Ordering::Relaxed);
}

/// An ordinary evaluation error, as in the original: the config that needed
/// the command is skipped with a warning and the run carries on.
fn refuse_command(name: &str) -> Res<()> {
    if ALLOW_COMMANDS.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }
    Err(format!(
        "the \"{name}\" function is not available during config generation; \
         pass --allow-config-command-execution to allow it"
    ))
}

fn memo<K: std::hash::Hash + Eq + Clone, T: Clone>(
    map: &DashMap<K, Memo<T>>,
    key: K,
    compute: impl FnOnce() -> Res<T>,
) -> Res<T> {
    let cell = match map.get(&key) {
        Some(c) => c.clone(),
        None => map.entry(key).or_default().clone(),
    };
    cell.get_or_init(compute).clone()
}

pub fn template_cache(path: &str) -> Res<Arc<Expr>> {
    memo(&engine().templates, path.to_string(), || {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read file {path}: {e}"))?;
        Ok(Arc::new(crate::hclparse::parse_template(&text)?))
    })
}

impl Engine {
    pub fn file(&self, path: &str) -> Res<Arc<ParsedFile>> {
        memo(&self.files, path.to_string(), || {
            parse::parse_file(path).map(Arc::new)
        })
    }

    pub fn exists(&self, path: &str) -> bool {
        if let Some(v) = self.exists.get(path) {
            return *v;
        }
        let v = std::fs::metadata(path).is_ok();
        self.exists.insert(path.to_string(), v);
        v
    }

    pub fn is_dir(&self, path: &str) -> bool {
        if let Some(v) = self.dirs.get(path) {
            return *v;
        }
        let v = std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false);
        self.dirs.insert(path.to_string(), v);
        v
    }

    /// `config.GetDefaultConfigPath`
    fn default_config_path(&self, dir: &str) -> String {
        if !self.is_dir(dir) && self.exists(dir) {
            return dir.to_string();
        }
        let json = paths::join2(dir, "terragrunt.hcl.json");
        if self.exists(&json) {
            return json;
        }
        paths::join2(dir, "terragrunt.hcl")
    }

    /// What `git rev-parse --show-toplevel` prints for `dir`, found by
    /// walking up to the nearest `.git` instead of starting a process.
    fn git_root(&self, dir: &str) -> Res<String> {
        if let Some(v) = self.git_roots.get(dir) {
            return v.clone();
        }
        let mut cur = paths::abs(dir);
        let result = loop {
            if self.exists(&paths::join2(&cur, ".git")) {
                let real = std::fs::canonicalize(&cur)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or(cur);
                break Ok(real);
            }
            let parent = paths::dir(&cur);
            if parent == cur {
                break Err(format!(
                    "fatal: not a git repository (or any of the parent directories): {dir}"
                ));
            }
            cur = parent;
        };
        self.git_roots.insert(dir.to_string(), result.clone());
        result
    }
}

// ---------------------------------------------------------------------------
// Parsing context
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Merge {
    No,
    Shallow,
    Deep,
    DeepMapOnly,
}

#[derive(Clone, Debug)]
pub struct IncludeCfg {
    pub name: String,
    pub path: String,
    pub expose: bool,
    pub merge: Merge,
}

/// Mirrors the parts of `TerragruntOptions` that evaluation depends on.
#[derive(Clone, Debug)]
pub struct Ctx {
    /// `TerragruntConfigPath`: the config being processed. While a parent is
    /// evaluated on behalf of a child, this is still the child.
    pub config_path: Arc<str>,
    /// `OriginalTerragruntConfigPath`
    pub original: Arc<str>,
}

impl Ctx {
    pub fn leaf(path: &str) -> Ctx {
        Ctx {
            config_path: Arc::from(path),
            original: Arc::from(path),
        }
    }

    fn working_dir(&self) -> String {
        paths::dir(&self.config_path)
    }
}

pub struct Base {
    pub includes: Vec<IncludeCfg>,
    pub has_locals_block: bool,
    pub locals: BTreeMap<String, Value>,
    roots: BTreeMap<String, Value>,
    /// Evaluating this consulted the original config path.
    uses_original: bool,
}

struct TgHost<'a> {
    eng: &'a Engine,
    ctx: &'a Ctx,
    base_dir: String,
    current: &'a [IncludeCfg],
    original: Option<&'a IncludeCfg>,
    /// False while include blocks themselves are being decoded.
    tracking: bool,
}

fn string_args(name: &str, args: &[Value]) -> Res<Vec<String>> {
    args.iter()
        .map(|a| match a {
            Value::Str(s) => Ok(s.to_string()),
            other => Err(format!(
                "Expected param of type string for {name} but got {}",
                other.type_name()
            )),
        })
        .collect()
}

fn str_list(items: &[&str]) -> Value {
    Value::list(items.iter().map(Value::str).collect())
}

impl TgHost<'_> {
    fn selected_include(&self, func: &str, params: &[String]) -> Res<Option<&IncludeCfg>> {
        if let Some(o) = self.original {
            return Ok(Some(o));
        }
        match self.current.len() {
            0 => Ok(None),
            1 => Ok(Some(&self.current[0])),
            _ => {
                if params.len() != 1 {
                    return Err(format!(
                        "Expected 1 params for function {func}, but got {}",
                        params.len()
                    ));
                }
                self.current
                    .iter()
                    .find(|i| i.name == params[0])
                    .map(Some)
                    .ok_or_else(|| {
                        format!(
                            "There is no include block in the current config with the label '{}'",
                            params[0]
                        )
                    })
            }
        }
    }

    fn include_dir(&self, inc: &IncludeCfg) -> String {
        let current = paths::dir(&self.ctx.config_path);
        let dir = paths::dir(&inc.path);
        if paths::is_abs(&dir) {
            dir
        } else {
            paths::join2(&current, &dir)
        }
    }

    fn path_relative_to_include(&self, params: &[String]) -> Res<String> {
        if !self.tracking {
            return Ok(".".into());
        }
        let Some(inc) = self.selected_include("path_relative_to_include", params)? else {
            return Ok(".".into());
        };
        let current = paths::dir(&self.ctx.config_path);
        paths::rel(&paths::abs(&self.include_dir(inc)), &paths::abs(&current))
    }

    fn path_relative_from_include(&self, params: &[String]) -> Res<String> {
        if !self.tracking {
            return Ok(".".into());
        }
        let Some(inc) = self.selected_include("path_relative_from_include", params)? else {
            return Ok(".".into());
        };
        let current = paths::dir(&self.ctx.config_path);
        paths::rel(&paths::abs(&current), &paths::abs(&self.include_dir(inc)))
    }

    fn find_in_parent_folders(&self, params: &[String]) -> Res<String> {
        if params.len() > 2 {
            return Err(format!(
                "Expected 0, 1, or 2 params for function find_in_parent_folders, but got {}",
                params.len()
            ));
        }
        let file_param = params.first().map(String::as_str).unwrap_or("");
        let mut previous = paths::abs(&paths::dir(&self.ctx.config_path));
        for _ in 0..MAX_FOLDERS_TO_CHECK {
            let current = paths::dir(&previous);
            if current == previous {
                if params.len() == 2 {
                    return Ok(params[1].clone());
                }
                return Err(format!(
                    "Could not find a {} in any of the parent folders of {}. Cause: Traversed all the way to the root.",
                    if file_param.is_empty() {
                        "terragrunt.hcl"
                    } else {
                        file_param
                    },
                    self.ctx.config_path
                ));
            }
            let candidate = if file_param.is_empty() {
                self.eng.default_config_path(&current)
            } else {
                paths::join2(&current, file_param)
            };
            if self.eng.exists(&candidate) {
                return Ok(candidate);
            }
            previous = current;
        }
        Err(format!(
            "Could not find a {} in any of the parent folders of {}. Cause: Exceeded maximum folders to check ({MAX_FOLDERS_TO_CHECK}).",
            if file_param.is_empty() {
                "terragrunt.hcl"
            } else {
                file_param
            },
            self.ctx.config_path
        ))
    }

    fn run_cmd(&self, mut args: Vec<String>) -> Res<String> {
        if args.is_empty() {
            return Err(
                "Empty string value is not allowed for parameter to the run_cmd function".into(),
            );
        }
        let current = paths::dir(&self.ctx.config_path);
        let mut cache_path = current.clone();
        let mut quiet = false;
        while let Some(first) = args.first() {
            match first.as_str() {
                "--terragrunt-quiet" => {
                    quiet = true;
                    args.remove(0);
                }
                "--terragrunt-global-cache" => {
                    cache_path = "_global_".to_string();
                    args.remove(0);
                }
                _ => break,
            }
        }
        if args.is_empty() {
            return Err(
                "Empty string value is not allowed for parameter to the run_cmd function".into(),
            );
        }
        let key = format!("{cache_path}-{args:?}");
        memo(&self.eng.commands, key, || {
            let output = std::process::Command::new(&args[0])
                .args(&args[1..])
                .current_dir(&current)
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(|e| format!("failed to run command {:?}: {e}", args[0]))?;
            if !quiet {
                use std::io::Write;
                let mut err = std::io::stderr().lock();
                let _ = err.write_all(&output.stdout);
                let _ = err.write_all(&output.stderr);
            }
            if !output.status.success() {
                return Err(format!(
                    "command {:?} in {current} exited with {}: {}",
                    args.join(" "),
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            Ok(stdout.strip_suffix('\n').unwrap_or(&stdout).to_string())
        })
    }
}

impl Host for TgHost<'_> {
    fn base_dir(&self) -> &str {
        &self.base_dir
    }

    fn call(&self, name: &str, args: &[Value]) -> Option<Res<Value>> {
        let strs = || string_args(name, args);
        let r: Res<Value> = match name {
            "find_in_parent_folders" => {
                strs().and_then(|p| self.find_in_parent_folders(&p).map(Value::str))
            }
            "path_relative_to_include" => {
                strs().and_then(|p| self.path_relative_to_include(&p).map(Value::str))
            }
            "path_relative_from_include" => {
                strs().and_then(|p| self.path_relative_from_include(&p).map(Value::str))
            }
            "get_parent_terragrunt_dir" => strs().and_then(|p| {
                let rel = self.path_relative_from_include(&p)?;
                let current = paths::dir(&self.ctx.config_path);
                Ok(Value::str(paths::abs(&paths::join2(&current, &rel))))
            }),
            "get_terragrunt_dir" => Ok(Value::str(paths::dir(&paths::abs(&self.ctx.config_path)))),
            "get_original_terragrunt_dir" => {
                ORIGINAL_USED.with(|c| c.set(true));
                Ok(Value::str(paths::dir(&paths::abs(&self.ctx.original))))
            }
            "get_working_dir" => refuse_command(name).map(|()| Value::str(self.ctx.working_dir())),
            "get_repo_root" => self.eng.git_root(&self.ctx.working_dir()).map(Value::str),
            "get_path_from_repo_root" => {
                let wd = self.ctx.working_dir();
                self.eng
                    .git_root(&wd)
                    .and_then(|root| paths::rel(&root, &wd))
                    .map(Value::str)
            }
            "get_path_to_repo_root" => {
                let wd = self.ctx.working_dir();
                self.eng
                    .git_root(&wd)
                    .and_then(|root| paths::rel(&wd, &root))
                    .map(|s| Value::str(s.trim()))
            }
            "get_env" => strs().and_then(|p| match p.len() {
                1 | 2 => {
                    if p[0].is_empty() {
                        return Err("InvalidEnvParamName: env variable name cannot be empty".into());
                    }
                    match self.eng.env.get(&p[0]) {
                        Some(v) => Ok(Value::str(v)),
                        None if p.len() == 2 => Ok(Value::str(&p[1])),
                        None => Err(format!(
                            "EnvVarNotFoundError: Required environment variable {} - not found",
                            p[0]
                        )),
                    }
                }
                n => Err(format!(
                    "InvalidGetEnvParams: Expected one or two parameters for get_env but got {n}"
                )),
            }),
            "run_cmd" => refuse_command(name)
                .and_then(|()| strs())
                .and_then(|p| self.run_cmd(p).map(Value::str)),
            "read_terragrunt_config" => {
                if args.is_empty() || args.len() > 2 {
                    Err(format!(
                        "Expected 1 or 2 params for function read_terragrunt_config, but got {}",
                        args.len()
                    ))
                } else {
                    string_args(name, &args[..1]).and_then(|p| {
                        read_terragrunt_config(self.eng, self.ctx, &p[0], args.get(1))
                    })
                }
            }
            "get_platform" => Ok(Value::str(std::env::consts::OS.replace("macos", "darwin"))),
            "get_terraform_command" | "get_terragrunt_source_cli_flag" => Ok(Value::str("")),
            "get_terraform_cli_args" | "get_default_retryable_errors" => Ok(Value::list(vec![])),
            "get_terraform_commands_that_need_vars" => Ok(str_list(&[
                "apply", "console", "destroy", "import", "plan", "push", "refresh",
            ])),
            "get_terraform_commands_that_need_input" => {
                Ok(str_list(&["apply", "import", "init", "plan", "refresh"]))
            }
            "get_terraform_commands_that_need_locking" => Ok(str_list(&[
                "apply", "destroy", "import", "plan", "refresh", "taint", "untaint",
            ])),
            "get_terraform_commands_that_need_parallelism" => {
                Ok(str_list(&["apply", "plan", "destroy"]))
            }
            "mark_as_read" => strs().and_then(|p| match p.first() {
                Some(path) => Ok(Value::str(path)),
                None => Err("mark_as_read requires a path".into()),
            }),
            "sops_decrypt_file" => refuse_command(name).and_then(|()| {
                Err("sops_decrypt_file() is not supported by this tool".to_string())
            }),
            "get_aws_account_id"
            | "get_aws_account_alias"
            | "get_aws_caller_identity_arn"
            | "get_aws_caller_identity_user_id"
            | "read_tfvars_file" => Err(format!(
                "{name}() is not supported by this tool; it needs credentials or external \
                 tooling the generator does not use"
            )),
            _ => return None,
        };
        Some(r)
    }
}

// ---------------------------------------------------------------------------
// Evaluation for stack discovery
// ---------------------------------------------------------------------------

/// Evaluates single attributes the way stack discovery does: with the
/// terragrunt functions and the `values` of a sidecar file, but without
/// locals, includes or dependencies.
///
/// The directory a generated unit will live in does not exist before
/// `terragrunt stack generate` has run, so the original replaces the two
/// functions that would run git there: `get_repo_root()` is the `--root`
/// directory, and `get_path_from_repo_root()` is the anchor directory
/// relative to it.
pub struct StackScope {
    ctx: Ctx,
    base_dir: String,
    roots: BTreeMap<String, Value>,
    repo_root: String,
    path_from_repo_root: Option<String>,
}

struct StackHost<'a> {
    inner: TgHost<'a>,
    scope: &'a StackScope,
}

impl Host for StackHost<'_> {
    fn base_dir(&self) -> &str {
        self.inner.base_dir()
    }

    fn call(&self, name: &str, args: &[Value]) -> Option<Res<Value>> {
        let fixed = match name {
            "get_repo_root" => Some(&self.scope.repo_root),
            "get_path_from_repo_root" => self.scope.path_from_repo_root.as_ref(),
            _ => None,
        };
        match fixed {
            Some(_) if !args.is_empty() => Some(Err(format!(
                "Too many function arguments: {name} takes no arguments"
            ))),
            Some(value) => Some(Ok(Value::str(value))),
            None => self.inner.call(name, args),
        }
    }
}

impl StackScope {
    /// `config_path` is what terragrunt believes it is processing (empty
    /// for a stack file, which the original evaluates with blank options),
    /// `base_dir` is where filesystem functions resolve relative paths, and
    /// `anchor_dir` is the directory `get_path_from_repo_root()` describes.
    pub fn new(config_path: &str, base_dir: &str, anchor_dir: &str, git_root: &str) -> Self {
        let ctx = Ctx::leaf(config_path);
        let roots = if config_path.is_empty() {
            BTreeMap::new()
        } else {
            initial_roots(engine(), &ctx)
        };
        let repo_root = paths::clean(git_root);
        // Outside the repository the original keeps the real function.
        let path_from_repo_root = paths::rel(&repo_root, anchor_dir)
            .ok()
            .filter(|rel| !rel.starts_with(".."));
        StackScope {
            ctx,
            base_dir: base_dir.to_string(),
            roots,
            repo_root,
            path_from_repo_root,
        }
    }

    pub fn eval(&self, e: &Expr) -> Res<Value> {
        let host = StackHost {
            inner: TgHost {
                eng: engine(),
                ctx: &self.ctx,
                base_dir: self.base_dir.clone(),
                current: &[],
                original: None,
                tracking: false,
            },
            scope: self,
        };
        // Nothing evaluated here is memoised, so it must not mark an
        // enclosing evaluation as depending on the original config path.
        let outer = ORIGINAL_USED.with(|c| c.replace(false));
        let result = Eval::new(&self.roots, &host).eval(e);
        ORIGINAL_USED.with(|c| c.set(outer));
        result
    }
}

struct NoFunctions;

impl Host for NoFunctions {
    fn base_dir(&self) -> &str {
        "."
    }

    fn call(&self, _name: &str, _args: &[Value]) -> Option<Res<Value>> {
        Some(Err("Function calls not allowed".into()))
    }
}

/// Evaluates an expression that needs neither functions nor variables, as
/// `hcl.Expression.Value(nil)` does. Anything else is an error.
pub fn eval_literal(e: &Expr) -> Res<Value> {
    if !crate::ast::is_static(e) {
        return Err("Functions and variables are not allowed here".into());
    }
    let roots = BTreeMap::new();
    Eval::new(&roots, &NoFunctions).eval(e)
}

// ---------------------------------------------------------------------------
// Base blocks: include, feature, locals
// ---------------------------------------------------------------------------

fn include_host<'a>(eng: &'a Engine, ctx: &'a Ctx, file: &ParsedFile) -> TgHost<'a> {
    TgHost {
        eng,
        ctx,
        base_dir: paths::dir(&file.path),
        current: &[],
        original: None,
        tracking: false,
    }
}

/// The `values` variable for the config being processed: the attributes of
/// a `terragrunt.values.hcl` file next to it, if there is one. A sidecar
/// that cannot be read or evaluated is ignored.
fn sidecar_values(eng: &Engine, ctx: &Ctx) -> Option<Value> {
    let dir = paths::dir(&ctx.config_path);
    if let Some(v) = eng.values.get(&dir) {
        return v.clone();
    }
    let path = paths::join2(&dir, "terragrunt.values.hcl");
    let result = (|| {
        if !eng.exists(&path) {
            return None;
        }
        let file = eng.file(&path).ok()?;
        let host = include_host(eng, ctx, &file);
        let roots = BTreeMap::new();
        let mut out = BTreeMap::new();
        for (name, expr) in &file.top_attrs {
            out.insert(name.clone(), Eval::new(&roots, &host).eval(expr).ok()?);
        }
        if let Some(e) = &file.inputs {
            out.insert("inputs".to_string(), Eval::new(&roots, &host).eval(e).ok()?);
        }
        Some(Value::map(out))
    })();
    eng.values.insert(dir, result.clone());
    result
}

/// Root variables available before locals exist.
fn initial_roots(eng: &Engine, ctx: &Ctx) -> BTreeMap<String, Value> {
    let mut roots = BTreeMap::new();
    if let Some(v) = sidecar_values(eng, ctx) {
        roots.insert("values".to_string(), v);
    }
    roots
}

/// Decode the `include` blocks of `file`. They are evaluated before locals
/// exist, so only functions are available.
pub fn eval_includes(eng: &Engine, file: &ParsedFile, ctx: &Ctx) -> Res<Vec<IncludeCfg>> {
    if file.includes.is_empty() {
        return Ok(vec![]);
    }
    let host = include_host(eng, ctx, file);
    let roots = initial_roots(eng, ctx);
    let mut ev = Eval::new(&roots, &host);
    let mut out = Vec::with_capacity(file.includes.len());
    for inc in &file.includes {
        let path = match &inc.path {
            Some(e) => ev
                .eval(e)
                .and_then(|v| v.to_string_lossy())
                .map_err(|e| format!("{}: include \"{}\": {e}", file.path, inc.name))?,
            None => {
                return Err(format!(
                    "{}: Missing required argument: The argument \"path\" is required in include block",
                    file.path
                ));
            }
        };
        let expose = match &inc.expose {
            Some(e) => match ev.eval(e)? {
                Value::Null => false,
                v => v.to_bool()?,
            },
            None => false,
        };
        let merge = match &inc.merge_strategy {
            Some(e) => match ev.eval(e)? {
                Value::Null => Merge::Shallow,
                v => match v.to_string_lossy()?.as_str() {
                    "no_merge" => Merge::No,
                    "shallow" => Merge::Shallow,
                    "deep" => Merge::Deep,
                    "deep_map_only" => Merge::DeepMapOnly,
                    other => {
                        return Err(format!(
                            "Included config {path} specifies an invalid merge strategy '{other}'"
                        ));
                    }
                },
            },
            None => Merge::Shallow,
        };
        out.push(IncludeCfg {
            name: inc.name.clone(),
            path,
            expose,
            merge,
        });
    }
    Ok(out)
}

/// True when `file` (which has no include) evaluates a `terraform.source`
/// using nothing but functions. The original tool treats everything else as
/// a "parent" config.
pub fn has_plain_terraform_source(eng: &Engine, file: &ParsedFile, ctx: &Ctx) -> bool {
    let Some(tf) = &file.terraform else {
        return false;
    };
    let Some(src) = tf.attr("source") else {
        return false;
    };
    let host = include_host(eng, ctx, file);
    let roots = initial_roots(eng, ctx);
    matches!(
        Eval::new(&roots, &host).eval(src),
        Ok(Value::Str(_) | Value::Num(_) | Value::Bool(_))
    )
}

fn include_target(ctx: &Ctx, inc: &IncludeCfg) -> String {
    if paths::is_abs(&inc.path) {
        inc.path.clone()
    } else {
        paths::join2(&paths::dir(&ctx.config_path), &inc.path)
    }
}

fn base_key(file: &ParsedFile, ctx: &Ctx, from_child: Option<&IncludeCfg>) -> BaseKey {
    (
        file.path.clone(),
        ctx.config_path.to_string(),
        ctx.original.to_string(),
        from_child.map(|i| i.path.clone()).unwrap_or_default(),
    )
}

pub fn eval_base(
    eng: &Engine,
    file: &Arc<ParsedFile>,
    ctx: &Ctx,
    from_child: Option<&IncludeCfg>,
) -> Res<Arc<Base>> {
    let base = memo(&eng.bases, base_key(file, ctx, from_child), || {
        let outer = ORIGINAL_USED.with(|c| c.replace(false));
        let result = eval_base_uncached(eng, file, ctx, from_child);
        let used = ORIGINAL_USED.with(|c| c.replace(outer));
        result.map(|mut b| {
            b.uses_original = used;
            Arc::new(b)
        })
    })?;
    if base.uses_original {
        ORIGINAL_USED.with(|c| c.set(true));
    }
    Ok(base)
}

fn eval_base_uncached(
    eng: &Engine,
    file: &Arc<ParsedFile>,
    ctx: &Ctx,
    from_child: Option<&IncludeCfg>,
) -> Res<Base> {
    let includes = eval_includes(eng, file, ctx)?;
    if !includes.is_empty()
        && let Some(child) = from_child
    {
        return Err(format!(
            "{} includes {}, which itself includes {}. Only one level of includes is allowed.",
            ctx.config_path,
            child.path,
            includes
                .iter()
                .map(|i| i.path.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ));
    }

    let mut roots: BTreeMap<String, Value> = initial_roots(eng, ctx);

    // Feature flags.
    if !file.features.is_empty() {
        let host = include_host(eng, ctx, file);
        let empty = initial_roots(eng, ctx);
        let mut flags = BTreeMap::new();
        for f in &file.features {
            let name = f.labels.first().cloned().unwrap_or_default();
            let default = match f.attr("default") {
                Some(e) => Eval::new(&empty, &host).eval(e)?,
                None => {
                    return Err(format!(
                        "feature flag {name} does not have a default value in {}",
                        file.path
                    ));
                }
            };
            let mut obj = BTreeMap::new();
            obj.insert("name".to_string(), Value::str(&name));
            obj.insert("value".to_string(), default);
            flags.insert(name, Value::map(obj));
        }
        roots.insert("feature".to_string(), Value::map(flags));
    }

    // Exposed includes.
    if !includes.is_empty()
        && let Some(v) = exposed_includes(eng, file, ctx, &includes)?
    {
        roots.insert("include".to_string(), v);
    }

    // Locals: evaluated in passes, each pass seeing the locals of the
    // previous ones, until nothing more can be evaluated.
    let mut locals: BTreeMap<String, Value> = BTreeMap::new();
    let has_locals_block = file.locals.is_some();
    if let Some(attrs) = &file.locals {
        let host = TgHost {
            eng,
            ctx,
            base_dir: paths::dir(&file.path),
            current: &includes,
            original: from_child,
            tracking: true,
        };
        let mut pending: Vec<&parse::LocalAttr> = attrs.iter().collect();
        let mut iterations = 0;
        while !pending.is_empty() {
            iterations += 1;
            if iterations > MAX_LOCALS_ITERATIONS {
                return Err("Maximum iterations reached in attempting to evaluate locals.".into());
            }
            roots.insert("local".to_string(), Value::map(locals.clone()));
            let mut next_pending = Vec::new();
            let mut progressed = false;
            let mut evaluated: Vec<(String, Value)> = Vec::new();
            for attr in pending {
                if local_blocker(attr, &locals).is_none() {
                    let v = Eval::new(&roots, &host)
                        .eval(&attr.expr)
                        .map_err(|e| format!("{}: local \"{}\": {e}", file.path, attr.name))?;
                    evaluated.push((attr.name.clone(), v));
                    progressed = true;
                } else {
                    next_pending.push(attr);
                }
            }
            locals.extend(evaluated);
            pending = next_pending;
            if !progressed {
                break;
            }
        }
        if !pending.is_empty() {
            let details: Vec<String> = pending
                .iter()
                .map(|a| {
                    format!(
                        "{}: {}",
                        a.name,
                        local_blocker(a, &locals).unwrap_or_default()
                    )
                })
                .collect();
            return Err(format!(
                "{}: Could not evaluate all locals in block. {}",
                file.path,
                details.join("; ")
            ));
        }
    }
    roots.insert("local".to_string(), Value::map(locals.clone()));

    Ok(Base {
        includes,
        has_locals_block,
        locals,
        roots,
        uses_original: false,
    })
}

/// Why a local cannot be evaluated yet, if it cannot.
fn local_blocker(attr: &parse::LocalAttr, done: &BTreeMap<String, Value>) -> Option<String> {
    for r in &attr.refs {
        match r.root.as_str() {
            "include" | "feature" | "values" => {}
            "local" => match r.path.first() {
                None => return Some("This local var name can not be determined.".into()),
                Some(name) if !done.contains_key(name) => {
                    return Some(format!(
                        "The local reference '{name}' is not evaluated. Either it is not ready \
                         yet in the current pass, or there was an error evaluating it in an \
                         earlier stage."
                    ));
                }
                Some(_) => {}
            },
            other => {
                return Some(format!(
                    "You can only reference to other local variables here, but it looks like \
                     you're referencing something else (\"{other}\" is not defined)"
                ));
            }
        }
    }
    None
}

fn exposed_includes(
    eng: &Engine,
    file: &ParsedFile,
    ctx: &Ctx,
    includes: &[IncludeCfg],
) -> Res<Option<Value>> {
    let bare = includes.len() == 1 && includes[0].name.is_empty();
    if bare {
        let inc = &includes[0];
        if !inc.expose {
            return Ok(None);
        }
        return include_value(eng, ctx, inc, &file.include_need(&inc.name, true)).map(Some);
    }
    let mut map = BTreeMap::new();
    for inc in includes {
        if inc.expose {
            let v = include_value(eng, ctx, inc, &file.include_need(&inc.name, false))?;
            map.insert(inc.name.clone(), v);
        }
    }
    Ok(Some(Value::map(map)))
}

fn include_value(eng: &Engine, ctx: &Ctx, inc: &IncludeCfg, need: &FieldNeed) -> Res<Value> {
    if inc.path.is_empty() {
        return Err(format!(
            "{}: included config is missing a path",
            ctx.config_path
        ));
    }
    let parent = eng.file(&include_target(ctx, inc))?;
    let base = eval_base(eng, &parent, ctx, Some(inc))?;
    // The original only parses an included config partially when it has
    // dependency blocks, in which case its inputs are not available.
    let allow_inputs = parent.dependency_blocks.is_empty();
    Ok(config_value(
        eng,
        &parent,
        &base,
        ctx,
        Some(inc),
        need,
        allow_inputs,
    ))
}

// ---------------------------------------------------------------------------
// Rendering a parsed config as a value (for exposed includes and
// read_terragrunt_config)
// ---------------------------------------------------------------------------

fn block_value(ev: &mut Eval, b: &AttrBlock) -> Value {
    let mut obj = BTreeMap::new();
    for (k, e) in &b.attrs {
        if let Ok(v) = ev.eval(e) {
            obj.insert(k.clone(), v);
        }
    }
    let mut nested: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    for (kind, nb) in &b.blocks {
        let label = nb.labels.first().cloned().unwrap_or_default();
        nested
            .entry(kind.clone())
            .or_default()
            .insert(label, block_value(ev, nb));
    }
    for (kind, items) in nested {
        obj.insert(kind, Value::map(items));
    }
    Value::map(obj)
}

fn config_value(
    eng: &Engine,
    file: &ParsedFile,
    base: &Base,
    ctx: &Ctx,
    from_child: Option<&IncludeCfg>,
    need: &FieldNeed,
    allow_inputs: bool,
) -> Value {
    let wants = |field: &str| match need {
        FieldNeed::All => true,
        FieldNeed::Some(set) => set.contains(field),
    };
    let host = TgHost {
        eng,
        ctx,
        base_dir: paths::dir(&file.path),
        current: &base.includes,
        original: from_child,
        tracking: true,
    };
    let mut ev = Eval::new(&base.roots, &host);
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    for k in [
        "terraform_binary",
        "terraform_version_constraint",
        "terragrunt_version_constraint",
        "download_dir",
        "iam_role",
        "iam_assume_role_session_name",
        "iam_web_identity_token",
    ] {
        out.insert(k.to_string(), Value::str(""));
    }
    out.insert(
        "locals".to_string(),
        if base.has_locals_block {
            Value::map(base.locals.clone())
        } else {
            Value::Null
        },
    );
    out.insert("inputs".to_string(), Value::Null);
    if allow_inputs
        && wants("inputs")
        && let Some(e) = &file.inputs
        && let Ok(v) = ev.eval(e)
    {
        out.insert("inputs".to_string(), v);
    }
    if wants("terraform")
        && let Some(tf) = &file.terraform
    {
        out.insert("terraform".to_string(), block_value(&mut ev, tf));
    }
    if wants("dependencies")
        && let Some(d) = &file.dependencies
    {
        out.insert("dependencies".to_string(), block_value(&mut ev, d));
    }
    if wants("dependency") && !file.dependency_blocks.is_empty() {
        let mut deps = BTreeMap::new();
        for d in &file.dependency_blocks {
            let name = d.labels.first().cloned().unwrap_or_default();
            deps.insert(name, block_value(&mut ev, d));
        }
        out.insert("dependency".to_string(), Value::map(deps));
    }
    let mut grouped: BTreeMap<String, Vec<&AttrBlock>> = BTreeMap::new();
    for (kind, b) in &file.other_blocks {
        if wants(kind) {
            grouped.entry(kind.clone()).or_default().push(b);
        }
    }
    for (kind, blocks) in grouped {
        let labelled = blocks.iter().any(|b| !b.labels.is_empty());
        let v = if labelled {
            Value::map(
                blocks
                    .iter()
                    .map(|b| {
                        (
                            b.labels.first().cloned().unwrap_or_default(),
                            block_value(&mut ev, b),
                        )
                    })
                    .collect(),
            )
        } else {
            block_value(&mut ev, blocks[0])
        };
        out.insert(kind, v);
    }
    for (k, e) in &file.top_attrs {
        if wants(k)
            && let Ok(v) = ev.eval(e)
        {
            out.insert(k.clone(), v);
        }
    }
    Value::map(out)
}

fn read_terragrunt_config(
    eng: &Engine,
    ctx: &Ctx,
    config_path: &str,
    default: Option<&Value>,
) -> Res<Value> {
    let mut target = if paths::is_abs(config_path) {
        config_path.to_string()
    } else {
        paths::join2(&paths::dir(&ctx.config_path), config_path)
    };
    if eng.is_dir(&target) {
        target = eng.default_config_path(&target);
    }
    let target = paths::clean(&target);
    if !eng.exists(&target) {
        return match default {
            Some(d) => Ok(d.clone()),
            None => Err(format!("Terragrunt config {target} not found")),
        };
    }

    // A result is shared between callers unless computing it consulted the
    // original config path, in which case it belongs to this caller only.
    if let Some(cell) = eng.read_configs.get(&target).map(|c| c.clone())
        && let Some(v) = cell.get()
    {
        return v.clone();
    }
    let cycle = READ_STACK.with(|s| s.borrow().contains(&target));
    if cycle {
        return Err(format!(
            "read_terragrunt_config cycle detected while reading {target}"
        ));
    }
    READ_STACK.with(|s| s.borrow_mut().push(target.clone()));
    let outer_taint = ORIGINAL_USED.with(|c| c.replace(false));
    let result = (|| {
        let sub = Ctx {
            config_path: Arc::from(target.as_str()),
            original: ctx.original.clone(),
        };
        let file = eng.file(&target)?;
        let base = eval_base(eng, &file, &sub, None)?;
        Ok(config_value(
            eng,
            &file,
            &base,
            &sub,
            None,
            &FieldNeed::All,
            true,
        ))
    })();
    let tainted = ORIGINAL_USED.with(|c| c.get());
    ORIGINAL_USED.with(|c| c.set(tainted || outer_taint));
    READ_STACK.with(|s| {
        s.borrow_mut().pop();
    });
    if !tainted {
        let cell = eng.read_configs.entry(target).or_default().clone();
        let _ = cell.set(result.clone());
    }
    result
}

// ---------------------------------------------------------------------------
// Partial parse: dependency, dependencies and terraform blocks, merged with
// included configs
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct ExtraArgs {
    pub name: String,
    pub arguments: Option<Vec<String>>,
    pub required_var_files: Option<Vec<String>>,
    pub optional_var_files: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default)]
pub struct Terraform {
    pub source: Option<String>,
    pub extra_args: Vec<ExtraArgs>,
}

#[derive(Clone, Debug)]
pub struct DepBlock {
    pub name: String,
    pub config_path: String,
    pub enabled: Option<bool>,
}

#[derive(Clone, Debug, Default)]
pub struct Partial {
    pub dep_blocks: Vec<DepBlock>,
    pub dependencies: Option<Vec<String>>,
    pub terraform: Option<Terraform>,
}

fn opt_string_list(v: Value, what: &str) -> Res<Option<Vec<String>>> {
    match v {
        Value::Null => Ok(None),
        Value::List(l) => l
            .iter()
            .map(|i| i.to_string_lossy())
            .collect::<Res<Vec<_>>>()
            .map(Some)
            .map_err(|e| format!("{what}: {e}")),
        other => Err(format!(
            "{what}: list of string required, got {}",
            other.type_name()
        )),
    }
}

fn append_unique(target: &mut Vec<String>, source: &[String]) {
    for p in source {
        if !target.contains(p) {
            target.push(p.clone());
        }
    }
}

/// Evaluate the attributes of a block that the generator reads, and only
/// those. Everything else in the block (environment variables for the plan,
/// hooks, mock outputs) is left alone: it cannot affect the generated
/// config, and it is where configs put the commands and secrets lookups
/// that must not run while a pull request is still unreviewed.
fn eval_block(
    ev: &mut Eval,
    b: &AttrBlock,
    what: &str,
    wanted: &[&str],
) -> Res<BTreeMap<String, Value>> {
    let mut out = BTreeMap::new();
    for (k, e) in &b.attrs {
        if !wanted.contains(&k.as_str()) {
            continue;
        }
        out.insert(
            k.clone(),
            ev.eval(e).map_err(|e| format!("{what}: {k}: {e}"))?,
        );
    }
    Ok(out)
}

pub fn partial_parse(
    eng: &Engine,
    file: &Arc<ParsedFile>,
    ctx: &Ctx,
    from_child: Option<&IncludeCfg>,
) -> Res<Arc<Partial>> {
    memo(&eng.partials, base_key(file, ctx, from_child), || {
        partial_parse_uncached(eng, file, ctx, from_child).map(Arc::new)
    })
}

fn partial_parse_uncached(
    eng: &Engine,
    file: &Arc<ParsedFile>,
    ctx: &Ctx,
    from_child: Option<&IncludeCfg>,
) -> Res<Partial> {
    let base = eval_base(eng, file, ctx, from_child)?;
    let host = TgHost {
        eng,
        ctx,
        base_dir: paths::dir(&file.path),
        current: &base.includes,
        original: from_child,
        tracking: true,
    };
    let mut ev = Eval::new(&base.roots, &host);
    let mut out = Partial::default();

    // dependency blocks
    for d in &file.dependency_blocks {
        let name = d.labels.first().cloned().unwrap_or_default();
        let what = format!("{}: dependency \"{name}\"", file.path);
        let attrs = eval_block(&mut ev, d, &what, &["config_path", "enabled"])?;
        let config_path = match attrs.get("config_path") {
            None => {
                return Err(format!(
                    "{what}: Missing required argument: The argument \"config_path\" is required"
                ));
            }
            Some(Value::Null) => continue,
            Some(Value::Str(s)) => s.to_string(),
            Some(other) => {
                return Err(format!(
                    "{what}: config_path must be a string, got {}",
                    other.type_name()
                ));
            }
        };
        let enabled = match attrs.get("enabled") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.to_bool().map_err(|e| format!("{what}: enabled: {e}"))?),
        };
        out.dep_blocks.push(DepBlock {
            name,
            config_path,
            enabled,
        });
    }
    if !out.dep_blocks.is_empty() {
        out.dependencies = Some(
            out.dep_blocks
                .iter()
                .filter(|d| d.enabled != Some(false))
                .map(|d| d.config_path.clone())
                .collect(),
        );
    }

    // dependencies block
    if let Some(d) = &file.dependencies {
        let what = format!("{}: dependencies", file.path);
        let attrs = eval_block(&mut ev, d, &what, &["paths"])?;
        let paths_val = attrs.get("paths").cloned().ok_or_else(|| {
            format!("{what}: Missing required argument: The argument \"paths\" is required")
        })?;
        let decoded = opt_string_list(paths_val, &what)?.unwrap_or_default();
        match &mut out.dependencies {
            Some(existing) => append_unique(existing, &decoded),
            None => out.dependencies = Some(decoded),
        }
    }

    // terraform block
    if let Some(tf) = &file.terraform {
        let what = format!("{}: terraform", file.path);
        let attrs = eval_block(&mut ev, tf, &what, &["source"])?;
        let mut t = Terraform {
            source: match attrs.get("source") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.to_string_lossy()
                        .map_err(|e| format!("{what}: source: {e}"))?,
                ),
            },
            extra_args: vec![],
        };
        for (kind, nb) in &tf.blocks {
            let label = nb.labels.first().cloned().unwrap_or_default();
            let nwhat = format!("{what}: {kind} \"{label}\"");
            if kind == "extra_arguments" {
                let mut nattrs = eval_block(
                    &mut ev,
                    nb,
                    &nwhat,
                    &["arguments", "required_var_files", "optional_var_files"],
                )?;
                let mut take = |k: &str| -> Res<Option<Vec<String>>> {
                    match nattrs.remove(k) {
                        Some(v) => opt_string_list(v, &format!("{nwhat}: {k}")),
                        None => Ok(None),
                    }
                };
                t.extra_args.push(ExtraArgs {
                    arguments: take("arguments")?,
                    required_var_files: take("required_var_files")?,
                    optional_var_files: take("optional_var_files")?,
                    name: label,
                });
            }
        }
        out.terraform = Some(t);
    }

    // Merge with included configs, last include first.
    let mut current = out;
    for inc in base.includes.iter().rev() {
        if inc.path.is_empty() {
            return Err(format!(
                "{}: included config is missing a path",
                ctx.config_path
            ));
        }
        let parent_file = eng.file(&include_target(ctx, inc))?;
        let parent = partial_parse(eng, &parent_file, ctx, Some(inc))?;
        match inc.merge {
            Merge::No => {}
            Merge::Shallow => current = shallow_merge((*parent).clone(), current),
            Merge::Deep => current = deep_merge((*parent).clone(), current),
            Merge::DeepMapOnly => {
                return Err(
                    "Unknown merge strategy deep_map_only for include (UNKNOWN_MERGE_STRATEGY)"
                        .into(),
                );
            }
        }
    }
    Ok(current)
}

fn merge_terraform(target: &mut Option<Terraform>, source: Option<Terraform>) {
    let Some(src) = source else { return };
    match target {
        None => *target = Some(src),
        Some(t) => {
            if src.source.is_some() {
                t.source = src.source;
            }
            for child in src.extra_args {
                match t.extra_args.iter().position(|a| a.name == child.name) {
                    Some(i) => t.extra_args[i] = child,
                    None => t.extra_args.push(child),
                }
            }
        }
    }
}

fn merge_dep_blocks(target: Vec<DepBlock>, source: Vec<DepBlock>, deep: bool) -> Vec<DepBlock> {
    let mut out = target;
    for dep in source {
        match out.iter().position(|d| d.name == dep.name) {
            Some(i) => {
                if deep {
                    if !dep.config_path.is_empty() {
                        out[i].config_path = dep.config_path;
                    }
                    if dep.enabled.is_some() {
                        out[i].enabled = dep.enabled;
                    }
                } else {
                    out[i] = dep;
                }
            }
            None => out.push(dep),
        }
    }
    out
}

/// `TerragruntConfig.Merge`: `cfg` is the included config, `source` the
/// config that includes it.
fn shallow_merge(mut cfg: Partial, source: Partial) -> Partial {
    merge_terraform(&mut cfg.terraform, source.terraform);
    cfg.dep_blocks = merge_dep_blocks(cfg.dep_blocks, source.dep_blocks, false);
    if let Some(src) = source.dependencies {
        match &mut cfg.dependencies {
            None => cfg.dependencies = Some(src),
            Some(existing) => append_unique(existing, &src),
        }
    }
    cfg
}

/// `TerragruntConfig.DeepMerge`
fn deep_merge(mut cfg: Partial, source: Partial) -> Partial {
    if let Some(src_paths) = &source.dependencies {
        let mut result: Vec<String> = Vec::new();
        if let Some(cfg_paths) = &cfg.dependencies {
            for d in &cfg.dep_blocks {
                if !source.dep_blocks.iter().any(|s| s.name == d.name) {
                    result.push(d.config_path.clone());
                }
            }
            for p in cfg_paths {
                if !cfg.dep_blocks.iter().any(|d| &d.config_path == p) {
                    result.push(p.clone());
                }
            }
        }
        result.extend(src_paths.iter().cloned());
        cfg.dependencies = Some(result);
    }
    cfg.dep_blocks = merge_dep_blocks(cfg.dep_blocks, source.dep_blocks, true);
    merge_terraform(&mut cfg.terraform, source.terraform);
    cfg
}
