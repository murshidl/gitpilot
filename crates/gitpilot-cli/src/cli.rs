use std::path::PathBuf;

use clap::{Parser, Subcommand};
use gitpilot_core::import::CiMode;
use gitpilot_core::scaffold::Template;
use gitpilot_core::scan::{ScanKind, Severity};
use gitpilot_core::servers::ConnectMethod;

#[derive(Debug, Parser)]
#[command(
    name = "gitpilot",
    version,
    about = "Portable GitHub and CI/CD manager"
)]
#[command(after_help = "Run without arguments to open the interactive setup and project manager.")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Authenticate with GitHub (the very first step)
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Manage GitPilot's machine-local configuration
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Create or inspect project workspaces
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },
    /// Create, discover, register, or clone projects
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },
    /// Create a new PRIVATE/PUBLIC GitHub repository and upload a local project
    Publish {
        #[arg(long)]
        path: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        /// Upload as public (default is private unless inside Public/)
        #[arg(long, conflicts_with = "private")]
        public: bool,
        #[arg(long, conflicts_with = "public")]
        private: bool,
        /// Skip the final interactive confirmation (not secret checks)
        #[arg(long)]
        yes: bool,
    },
    /// Stage reviewed files, commit changes, and push (never force-push)
    Push {
        #[arg(long)]
        path: Option<PathBuf>,
        #[arg(short, long, default_value = "Update project")]
        message: String,
        #[arg(long)]
        yes: bool,
    },
    /// Safely fetch, fast-forward and push committed changes
    Sync {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Manage GitHub repository links, visibility and listing
    Repo {
        #[command(subcommand)]
        action: RepoAction,
    },
    /// Detect technology, generate CI/CD, run checks and monitor actions
    Pipeline {
        #[command(subcommand)]
        action: PipelineAction,
    },
    /// Scan for leaked secrets, vulnerable code, vulnerable dependencies and misconfigurations
    #[command(
        after_help = "Examples:\n  gitpilot scan\n  gitpilot scan --path C:\\Projects\\app --fail-on medium\n  gitpilot scan --only secrets,deps --json report.json\n  gitpilot scan --image myapp:latest\n  gitpilot scan --tools"
    )]
    Scan {
        #[arg(long)]
        path: Option<PathBuf>,
        /// Fail when a finding is at or above this level (default from gitpilot.toml, else high)
        #[arg(long, value_enum)]
        fail_on: Option<Severity>,
        /// Run only some scanners (comma separated)
        #[arg(long, value_enum, value_delimiter = ',')]
        only: Vec<ScanKind>,
        /// Scan only the working tree for secrets, not the whole Git history
        #[arg(long)]
        no_history: bool,
        /// Do not fall back to Docker images for missing scanners
        #[arg(long)]
        no_docker: bool,
        /// Write the full report as JSON
        #[arg(long)]
        json: Option<PathBuf>,
        /// Also scan a local container image (e.g. myapp:latest) for vulnerable packages
        #[arg(long)]
        image: Option<String>,
        /// Show which scanners are installed / available via Docker, then exit
        #[arg(long)]
        tools: bool,
    },
    /// Deploy to an environment (gitpilot env list), or the legacy staging / production
    Deploy {
        /// Environment name (uat, prod, ...) or staging / production
        target: String,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Create, switch and push branches; set up develop
    Branch {
        #[command(subcommand)]
        action: BranchAction,
    },
    /// Pull requests: open, list, merge when checks are green
    Pr {
        #[command(subcommand)]
        action: PrAction,
    },
    /// Connect servers for deployments (stored on this PC; SSH key login, no passwords)
    Server {
        #[command(subcommand)]
        action: ServerAction,
    },
    /// Deploy environments of a project (uat, prod, ...) on connected servers
    Env {
        #[command(subcommand)]
        action: EnvAction,
    },
    /// Stop tracking files or folders (they stay on disk), add .gitignore rules, commit
    #[command(
        after_help = "Examples:\n  gitpilot untrack .env --dry-run\n  gitpilot untrack node_modules dist -m \"Stop tracking build output\"\n\nHistory is not rewritten: anything already pushed stays in GitHub's history (rotate secrets)."
    )]
    Untrack {
        /// Repository-relative files or folders (no arguments: list suggestions)
        items: Vec<String>,
        #[arg(short, long, default_value = "Stop tracking files with GitPilot")]
        message: String,
        /// Only show what would change
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Run the project with Docker Desktop on this PC (Deploy to This PC)
    Local {
        #[command(subcommand)]
        action: LocalAction,
    },
    /// Show current account, project status and pipeline state
    Status {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Open the interactive manager
    Wizard,
}

#[derive(Debug, Subcommand)]
pub enum AuthAction {
    /// Browser login (requests the `workflow` scope so generated workflows can be pushed)
    Login,
    /// Show gh's status plus GitPilot's scope check
    Status,
    /// Add the `workflow` scope to the active login (gh auth refresh -s workflow)
    Refresh,
    /// Show accounts known to GitHub CLI
    Accounts,
    /// Switch the active authenticated GitHub.com account
    Switch {
        #[arg(long)]
        user: Option<String>,
    },
    Logout {
        #[arg(long)]
        user: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ConfigAction {
    Show,
    SetRoot { path: PathBuf },
}

#[derive(Debug, Subcommand)]
pub enum WorkspaceAction {
    /// Create Private/ and Public/ in the configured root
    Init,
    /// List projects in Private/ and Public/
    Scan,
}

#[derive(Debug, Subcommand)]
pub enum ProjectAction {
    /// Create a new local project folder; with --template a ready project (git, first
    /// commit, gitpilot.toml + pinned workflow), optionally published
    #[command(
        after_help = "Examples:\n  gitpilot project new my-tool --template rust --publish --open\n  gitpilot project new site --template nextjs --private --publish\n\nWithout --template only an empty folder with README/.gitignore is created (as before)."
    )]
    New {
        name: String,
        /// rust, node-ts, python, static, docker or nextjs (create-next-app)
        #[arg(long, value_enum)]
        template: Option<Template>,
        #[arg(long, conflicts_with = "private")]
        public: bool,
        #[arg(long, conflicts_with = "public")]
        private: bool,
        /// Create the GitHub repository and push (asks first; PUBLIC asks separately)
        #[arg(long, requires = "template")]
        publish: bool,
        /// Open the new project in VS Code / Cursor
        #[arg(long, requires = "template")]
        open: bool,
        /// Also create the develop branch (CI on it, UAT deploys from it) and protect main
        #[arg(long, requires = "template")]
        develop: bool,
    },
    /// Forget a registered project (the folder is not touched)
    Remove {
        /// Registered name or folder path
        project: String,
    },
    /// Onboard an existing project: health report, then GitPilot setup via a pull request
    /// (branch gitpilot/setup; the default branch is never pushed)
    Import {
        #[arg(long)]
        path: Option<PathBuf>,
        /// What happens to existing workflows
        #[arg(long, value_enum, default_value_t = CiMode::SideBySide)]
        mode: CiMode,
        /// Skip the commit/push confirmation for the setup pull request
        #[arg(long)]
        yes_pr: bool,
        /// Only print the health report and the proposed files
        #[arg(long)]
        dry_run: bool,
        /// Folder without git/origin: publish as PUBLIC (default private; asks separately)
        #[arg(long)]
        public: bool,
        /// First add GitPilot's missing .gitignore rules (.env, keys, build output)
        #[arg(long)]
        fix_gitignore: bool,
    },
    /// Show GitPilot's setup pull request and its checks; --merge squash-merges it when green
    Pr {
        #[arg(long)]
        path: Option<PathBuf>,
        /// PR number (default: the gitpilot/setup PR)
        #[arg(long)]
        number: Option<u64>,
        #[arg(long)]
        merge: bool,
    },
    /// Register an existing folder without moving it
    Add { path: PathBuf },
    /// List all workspace and registered projects
    List,
    /// Identify the technology of a project
    Detect {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Clone an existing GitHub repository into Private/ or Public/
    Clone { repo: String },
}

#[derive(Debug, Subcommand)]
pub enum RepoAction {
    /// Link an existing local Git project to an existing GitHub repository
    Link {
        repo: String,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    List {
        #[arg(long)]
        owner: Option<String>,
    },
    /// Check remote visibility; does not change it
    Info {
        #[arg(long)]
        path: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum PipelineAction {
    /// Create a project config and GitHub Actions workflow
    Init {
        #[arg(long)]
        path: Option<PathBuf>,
        /// Include Docker image publishing and self-hosted runner deployment jobs
        #[arg(long)]
        with_deploy: bool,
        /// Replace an existing generated workflow (does not replace gitpilot.toml)
        #[arg(long)]
        force: bool,
    },
    /// Re-resolve every GitHub Action to its current commit SHA and regenerate the workflow
    Pin {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Verify local project pipeline configuration and detect prerequisites
    Validate {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Overwrite a hand-edited GitPilot workflow with the generated version
    Resync {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Stop managing the workflow (managed = false); GitPilot never regenerates it again
    Eject {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Execute detected checks locally (may execute project build scripts)
    Run {
        #[arg(long)]
        path: Option<PathBuf>,
        #[arg(long)]
        yes: bool,
    },
    /// View GitHub Actions runs for the project
    Status {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// View the most recent GitHub Actions run logs interactively
    Watch {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Why a run failed: failed job/step, last log lines, file:line references, hints
    Failures {
        /// Run id (default: the latest failed run)
        #[arg(long)]
        run: Option<u64>,
        /// Open the first referenced file in VS Code / Cursor at its line
        #[arg(long)]
        open: bool,
        #[arg(long)]
        path: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum LocalAction {
    /// What would run (Dockerfile source, port, database, files GitPilot would add)
    Plan {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Build and start with Docker Compose, then health-check (asks first)
    Up {
        /// Local Postgres container (Prisma + PostgreSQL projects)
        #[arg(long)]
        postgres: bool,
        /// Write the generated Dockerfile / .dockerignore into the project when missing
        #[arg(long)]
        write_files: bool,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Containers and their health
    Status {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Last log lines of the local containers
    Logs {
        #[arg(long, default_value_t = 200)]
        tail: u32,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Stop and remove the containers (the database volume is kept)
    Down {
        #[arg(long)]
        path: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ServerAction {
    /// Add a server (then: gitpilot server test NAME)
    #[command(
        after_help = "Examples:\n  gitpilot server add uat --host 10.0.0.15 --user deploy --method runner\n  gitpilot server add prod --host app.example.com --user deploy --method ssh --port 2222\n\nrunner: GitPilot installs GitHub's runner on the server (internal/VPN servers, outbound only).\nssh:    GitHub's runners SSH in with a deploy key GitPilot creates (internet-reachable servers)."
    )]
    Add {
        name: String,
        #[arg(long)]
        host: String,
        #[arg(long)]
        user: String,
        #[arg(long, default_value_t = 22)]
        port: u16,
        #[arg(long, value_enum, default_value_t = ConnectMethod::Runner)]
        method: ConnectMethod,
        /// Base folder for deployments on the server
        #[arg(long, default_value = gitpilot_core::servers::DEFAULT_DEPLOY_DIR)]
        dir: String,
        /// Update an existing server
        #[arg(long)]
        replace: bool,
    },
    /// List connected servers
    List,
    /// Test the SSH connection and what deploys need (Docker, Compose, curl, sudo)
    Test { name: String },
    /// Forget a server on this PC (nothing on the server or GitHub changes)
    Remove { name: String },
}

#[derive(Debug, Subcommand)]
pub enum EnvAction {
    /// Connect this project to a server as an environment and regenerate the workflow
    #[command(
        after_help = "Examples:\n  gitpilot env add uat --server uat --auto\n  gitpilot env add prod --server prod --approval --health-url http://127.0.0.1:8000/health"
    )]
    Add {
        name: String,
        #[arg(long)]
        server: String,
        /// Deploy on every push to the default branch (otherwise only with gitpilot deploy)
        #[arg(long)]
        auto: bool,
        /// Require your approval on GitHub before each deploy (recommended for prod)
        #[arg(long)]
        approval: bool,
        /// Health check URL, called on the server after the containers start
        #[arg(long)]
        health_url: Option<String>,
        /// Branch deployed here (default: develop for non-production names when the
        /// project has develop, else main)
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// List the project's environments
    List {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Remove an environment from gitpilot.toml and the workflow
    Remove {
        name: String,
        #[arg(long)]
        path: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum BranchAction {
    /// Branches here and on GitHub (fetches first)
    List {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Create a branch (from the current one or --from), switch to it and push it
    New {
        name: String,
        #[arg(long)]
        from: Option<String>,
        /// Keep it local (push later with gitpilot branch push)
        #[arg(long)]
        no_push: bool,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Switch to a branch (a GitHub-only branch is checked out tracking origin)
    Switch {
        name: String,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Push the current branch to origin (secret gate, never force)
    Push {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Create develop from main, run CI on it, protect main (pull requests only)
    SetupDevelop {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Bring a base branch (default develop) into the current branch: merge, or --rebase
    Update {
        #[arg(long, default_value = "develop")]
        from: String,
        /// Rebase instead of merge (feature branches only; never main/develop)
        #[arg(long)]
        rebase: bool,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Continue a merge/rebase after resolving its conflicts
    Continue {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Abort a merge/rebase (the branch is restored)
    Abort {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Push a rebased feature branch with --force-with-lease (asks; never main/develop)
    ForcePush {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Delete the local copy of a branch that was merged / deleted on GitHub (asks)
    DeleteLocal {
        name: String,
        #[arg(long)]
        path: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum PrAction {
    /// Open pull requests with their checks
    List {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Open a PR from the current branch or --from (pushes it first)
    Open {
        /// Target branch (develop for features, main for a release)
        #[arg(long)]
        base: String,
        /// Source branch (default: the current branch)
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Merge when every check is green (asks; release = merge commit, features = squash)
    Merge {
        number: u64,
        #[arg(long)]
        path: Option<PathBuf>,
    },
}
