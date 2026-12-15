//! terragrunt-atlantis-config: generates an Atlantis repo config for a
//! repository of terragrunt projects.
//!
//! A Rust port of <https://github.com/dbccompany/terragrunt-atlantis-config>
//! (v1.26.5, both engines) with the same command line and byte-identical
//! output for the features it implements.

mod ast;
mod config_guard;
mod engine_cli;
mod eval;
mod funcs;
mod generate;
mod gojson;
mod gosort;
mod hclident;
mod hclparse;
mod hclsyntax;
mod json_cfg;
mod parse;
mod paths;
mod stacks;
mod tfmod;
mod tg;
mod value;
mod yaml;

use clap::{ArgAction, Args, Parser, Subcommand};

/// The work is many small allocations on many threads. The Linux release
/// binaries are static musl builds, and musl's allocator takes one lock for
/// all of them: on a 96-core host, fifteen threads ran more than twice as
/// slowly as one. mimalloc keeps a heap per thread.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Set this environment variable to leave out the start and end lines.
const QUIET_ENV: &str = "TERRAGRUNT_ATLANTIS_CONFIG_QUIET";

/// The upstream release whose behaviour this port reproduces.
const UPSTREAM_VERSION: &str = "1.26.5";

#[derive(Parser)]
#[command(
    name = "terragrunt-atlantis-config",
    about = "Generates Atlantis Config for Terragrunt projects",
    disable_version_flag = true
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Makes atlantis config
    Generate(Box<GenerateArgs>),
    /// Version of terragrunt-atlantis-config
    Version,
}

/// Boolean flags follow the original's conventions: `--flag`,
/// `--flag=true` and `--flag=false`.
#[derive(Args)]
struct GenerateArgs {
    /// Enable auto plan. Default is disabled
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    autoplan: bool,

    /// Enable auto merge. Default is disabled
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    automerge: bool,

    /// Ignore parent terragrunt configs (those which don't reference a terraform module). Default is enabled
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = true, default_missing_value = "true")]
    ignore_parent_terragrunt: bool,

    /// Create a project for the parent terragrunt configs (those which don't reference a terraform module). Default is disabled
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    create_parent_project: bool,

    /// When true, dependencies found in `dependency` blocks will be ignored
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    ignore_dependency_blocks: bool,

    /// CLI engine only. When true, a dependency on an ancestor directory (a unit whose directory also contains its dependents) is watched non-recursively: only the ancestor's own files, and the files it reads from beneath its directory, so sibling units no longer re-plan each other. Default is false, which watches every .hcl and .tf* file in the ancestor's whole subtree
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    disable_watch_ancestor_dependencies_recursively: bool,

    /// Enables plans and applys to happen in parallel. Default is enabled
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = true, default_missing_value = "true")]
    parallel: bool,

    /// Use different workspace for each project. Default is use default workspace
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    create_workspace: bool,

    /// Add different name for each project. Default is false
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    create_project_name: bool,

    /// Preserves workflows from old output files. Default is true
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = true, default_missing_value = "true")]
    preserve_workflows: bool,

    /// Preserves projects from old output files to enable incremental builds. Default is false
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    preserve_projects: bool,

    /// When true, a module depends not only on its dependencies, but on all dependencies of its dependencies all the way down. Default is true
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = true, default_missing_value = "true")]
    cascade_dependencies: bool,

    /// Name of the workflow to be customized in the atlantis server. Default is to not set
    #[arg(long, default_value = "")]
    workflow: String,

    /// Requirements that must be satisfied before `atlantis apply` can be run. Can be overridden by locals
    #[arg(long, value_delimiter = ',', action = ArgAction::Append)]
    apply_requirements: Vec<String>,

    /// Path of the file where configuration will be generated. Default is not to write to file
    #[arg(long, default_value = "")]
    output: String,

    /// Comma-separated paths or glob expressions to the directories you want scope down the config for. Default is all files in root
    #[arg(long, value_delimiter = ',', action = ArgAction::Append)]
    filter: Vec<String>,

    /// Path to the root directory of the git repo you want to build config for. Default is current dir
    #[arg(long)]
    root: Option<String>,

    /// Default terraform version to specify for all modules. Can be overriden by locals
    #[arg(long, default_value = "")]
    terraform_version: String,

    /// Number of executors used for parallel generation of projects. Default is 15
    #[arg(long, default_value_t = 15)]
    num_executors: i64,

    /// Comma-separated names of arbitrary hcl files in the terragrunt hierarchy to create Atlantis projects for. Disables the --filter flag
    #[arg(long, value_delimiter = ',', action = ArgAction::Append)]
    project_hcl_files: Vec<String>,

    /// Creates Atlantis projects for terragrunt child modules below the directories containing the HCL files defined in --project-hcl-files
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    create_hcl_project_childs: bool,

    /// Creates Atlantis projects for terragrunt child modules outside the directories containing the HCL files defined in --project-hcl-files
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = true, default_missing_value = "true")]
    create_hcl_project_external_childs: bool,

    /// Creates Atlantis projects only for project hcl files with locals: atlantis_project = true
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    use_project_markers: bool,

    /// Computes execution_order_groups for projects
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    execution_order_groups: bool,

    /// Computes depends_on for projects. Requires --create-project-name.
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    depends_on: bool,

    /// Default terraform distribution to specify for all modules (e.g. "tofu"). Can be overridden by the atlantis_terraform_distribution local
    #[arg(long, default_value = "")]
    terraform_distribution: String,

    /// Only include projects whose autoplan triggers were touched between the given git ref and HEAD (e.g. origin/main)
    #[arg(long, default_value = "")]
    filter_git: String,

    /// Tell Atlantis to delete the source branch on merge
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    delete_source_branch_on_merge: bool,

    /// Parsing engine: 'cli' discovers via the terragrunt binary (required for terragrunt v1.x), 'library' uses the embedded evaluator, 'auto' picks cli when terragrunt v1+ is installed and library otherwise
    #[arg(long, default_value = "auto")]
    engine: String,

    /// Comma-separated paths or glob expressions to subtract from the discovered projects. Directories and everything beneath a matched directory are dropped
    #[arg(long, value_delimiter = ',', action = ArgAction::Append)]
    exclude: Vec<String>,

    /// Allow command-executing config functions (run_cmd, sops_decrypt_file) during generation. Off by default
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    allow_config_command_execution: bool,

    /// Not in the original; library engine only. Turn a --filter that matches no directory into a warning instead of an error, for one filter list used on branches that predate some of its directories
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    allow_unmatched_filters: bool,

    /// Enable Terragrunt stack discovery and generation. Stacks are discovered from terragrunt.stack.hcl files and, optionally, from the file given by --stack-definition-file
    #[arg(long, action = ArgAction::Set, num_args = 0..=1, require_equals = true,
          default_value_t = false, default_missing_value = "true")]
    enable_stacks: bool,

    /// Default workflow name for stack projects. If not set, uses the value from --workflow flag or stack configuration
    #[arg(long, default_value = "")]
    stack_workflow: String,

    /// Path to a YAML/JSON file defining additional stacks (relative to --root when not absolute). Only used together with --enable-stacks
    #[arg(long, default_value = "")]
    stack_definition_file: String,

    /// Positional arguments are accepted and ignored, as in the original.
    #[arg(hide = true)]
    ignored: Vec<String>,
}

fn generate(a: GenerateArgs, create_project_name_given: bool) -> Result<(), String> {
    if a.depends_on && !create_project_name_given {
        return Err("required flag(s) \"create-project-name\" not set".into());
    }
    let _ = (a.create_parent_project, &a.ignored);
    let output_path = a.output.clone();
    let opts = generate::Opts {
        git_root: a.root.unwrap_or_else(|| paths::cwd().to_string()),
        autoplan: a.autoplan,
        automerge: a.automerge,
        ignore_parent_terragrunt: a.ignore_parent_terragrunt,
        ignore_dependency_blocks: a.ignore_dependency_blocks,
        disable_watch_ancestor_dependencies_recursively: a
            .disable_watch_ancestor_dependencies_recursively,
        // Any value other than these three is the library engine, as in
        // the original.
        engine: a.engine,
        parallel: a.parallel,
        create_workspace: a.create_workspace,
        create_project_name: a.create_project_name,
        default_terraform_version: a.terraform_version,
        default_workflow: a.workflow,
        filter_paths: a.filter,
        output_path: a.output,
        preserve_workflows: a.preserve_workflows,
        preserve_projects: a.preserve_projects,
        cascade_dependencies: a.cascade_dependencies,
        default_apply_requirements: a.apply_requirements,
        num_executors: a.num_executors.max(1) as usize,
        project_hcl_files: a.project_hcl_files,
        create_hcl_project_childs: a.create_hcl_project_childs,
        create_hcl_project_external_childs: a.create_hcl_project_external_childs,
        use_project_markers: a.use_project_markers,
        execution_order_groups: a.execution_order_groups,
        depends_on: a.depends_on,
        exclude_paths: a.exclude,
        default_terraform_distribution: a.terraform_distribution,
        git_filter: a.filter_git,
        delete_source_branch_on_merge: a.delete_source_branch_on_merge,
        allow_config_command_execution: a.allow_config_command_execution,
        allow_unmatched_filters: a.allow_unmatched_filters,
        enable_stacks: a.enable_stacks,
        stack_workflow: a.stack_workflow,
        stack_definition_file: a.stack_definition_file,
    };
    // A line when the run starts and one when it ends, so that a run with
    // no errors still shows up in the Atlantis hook output. They go to
    // standard error, which keeps standard output clean for the config.
    let status = std::env::var_os(QUIET_ENV).is_none();
    let started = std::time::Instant::now();
    if status {
        let scope = if opts.filter_paths.is_empty() {
            "no filters".to_string()
        } else {
            format!("{} filter(s)", opts.filter_paths.len())
        };
        eprintln!(
            "terragrunt-atlantis-config: generating Atlantis config for {} ({scope})",
            opts.git_root
        );
    }
    let (yaml, projects) = generate::run(opts)?;
    let destination = if output_path.is_empty() {
        print!("{yaml}");
        "standard output".to_string()
    } else {
        // The original ignores a failed write; reporting it is safer.
        std::fs::write(&output_path, yaml)
            .map_err(|e| format!("failed to write {output_path}: {e}"))?;
        output_path
    };
    if status {
        eprintln!(
            "terragrunt-atlantis-config: done, wrote {projects} project(s) to {destination} in {:.2}s",
            started.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Command::Version => println!(
            "terragrunt-atlantis-config {} (Rust port; output-compatible with upstream v{UPSTREAM_VERSION})",
            env!("CARGO_PKG_VERSION")
        ),
        Command::Generate(args) => {
            let given = std::env::args().any(|a| a.starts_with("--create-project-name"));
            if let Err(e) = generate(*args, given) {
                eprintln!("Error: {}", value::display_error(&e));
                std::process::exit(1);
            }
        }
    }
}
