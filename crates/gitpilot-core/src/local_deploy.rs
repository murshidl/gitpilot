//! Deploy to This PC: build and run a project with Docker Desktop (Docker Compose).
//!
//! - Uses the project's own `Dockerfile`, or generates one for Next.js / Node apps
//!   (multi-stage, non-root, `HEALTHCHECK`, Next.js standalone output when enabled).
//!   Generated `Dockerfile` / `.dockerignore` are written into the project only when
//!   you choose to (never overwritten); you commit them like any other change.
//! - The compose file, a generated local-only Postgres password and a local
//!   `AUTH_SECRET` live OUTSIDE the repository (GitPilot's data folder), so nothing
//!   secret can be committed. The project's own `.env` (git-ignored) is passed to the app
//!   at runtime if it exists; the local database URL overrides its `DATABASE_URL`.
//! - Ports are published on 127.0.0.1 only. Start is always confirmed (it runs the
//!   project's install/build scripts inside Docker). Stop keeps the database volume.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::project::{self, ProjectKind};
use crate::scan::{self, DockerState};
use crate::ui::{ChildCommand, ChildPurpose, ConfirmKind, StepKind, Ui, UiExt};
use crate::{process, util};

/// Base images of generated files (tags; re-checked in the version report).
pub const NODE_IMAGE: &str = "node:24-alpine";
pub const POSTGRES_IMAGE: &str = "postgres:17-alpine";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GeneratedFile {
    /// Repository-relative.
    pub path: String,
    pub content: String,
    /// Already in the project (then it is used as is and never overwritten).
    pub exists: bool,
}

/// What Deploy to This PC would do (read-only).
#[derive(Debug, Clone, Serialize)]
pub struct LocalPlan {
    pub project: String,
    pub supported: bool,
    /// Why it is not supported (no Dockerfile and not a Node/Next.js app).
    pub reason: Option<String>,
    pub docker: DockerState,
    /// "existing Dockerfile" | "Next.js (generated)" | "Node.js (generated)"
    pub source: String,
    pub has_dockerfile: bool,
    /// Dockerfile / .dockerignore GitPilot would add (with `exists` flags).
    pub files: Vec<GeneratedFile>,
    pub port: u16,
    pub url: String,
    pub next_standalone: Option<bool>,
    pub prisma: bool,
    /// Prisma with PostgreSQL: offer a local Postgres container.
    pub postgres_suggested: bool,
    /// The project's .env is passed to the app at runtime.
    pub uses_env_file: bool,
    /// GitPilot's local compose file (outside the repository).
    pub compose_file: String,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ServiceState {
    pub service: String,
    pub state: String,
    pub health: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalStatus {
    pub running: bool,
    pub services: Vec<ServiceState>,
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalResult {
    pub url: String,
    pub healthy: bool,
    /// HTTP status of the health check (0 = no answer).
    pub http_status: u16,
    pub services: Vec<ServiceState>,
    pub written: Vec<String>,
}

/// Options for [`up`].
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct UpRequest {
    /// Run a local Postgres container (Prisma + PostgreSQL projects).
    pub postgres: bool,
    /// Write the generated Dockerfile / .dockerignore into the project if missing.
    pub write_files: bool,
    /// Host port (default: the plan's port).
    pub port: Option<u16>,
    pub yes: bool,
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn package_json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&read(&path.join("package.json"))).unwrap_or_default()
}

fn has_dep(pkg: &serde_json::Value, name: &str) -> bool {
    ["dependencies", "devDependencies"]
        .iter()
        .any(|k| pkg[k].get(name).is_some())
}

fn next_config(path: &Path) -> Option<String> {
    [
        "next.config.ts",
        "next.config.mjs",
        "next.config.js",
        "next.config.cjs",
    ]
    .iter()
    .map(|f| path.join(f))
    .find(|p| p.is_file())
    .map(|p| read(&p))
}

/// `output: "standalone"` in next.config.*.
pub fn is_standalone(config: &str) -> bool {
    let compact: String = config.chars().filter(|c| !c.is_whitespace()).collect();
    compact.contains("output:\"standalone\"") || compact.contains("output:'standalone'")
}

/// (install command, run-script prefix, lockfile) by package manager.
fn package_manager(path: &Path) -> (&'static str, &'static str, Option<&'static str>) {
    if path.join("pnpm-lock.yaml").is_file() {
        (
            "corepack enable && pnpm install --frozen-lockfile",
            "pnpm run",
            Some("pnpm-lock.yaml"),
        )
    } else if path.join("yarn.lock").is_file() {
        (
            "corepack enable && yarn install --frozen-lockfile",
            "yarn run",
            Some("yarn.lock"),
        )
    } else if path.join("package-lock.json").is_file() {
        ("npm ci", "npm run", Some("package-lock.json"))
    } else {
        ("npm install", "npm run", None)
    }
}

const DOCKERIGNORE: &str =
    "# Generated by GitPilot: keep secrets and build output out of Docker images.
.git
.env
.env.*
!.env.example
node_modules
.next
dist
out
coverage
*.pem
*.key
npm-debug.log*
";

const HEALTHCHECK: &str = r#"HEALTHCHECK --interval=10s --timeout=5s --start-period=40s --retries=6 \
  CMD node -e "fetch('http://127.0.0.1:'+(process.env.PORT||3000)+'/').then(r=>process.exit(r.status<500?0:1)).catch(()=>process.exit(1))""#;

/// Multi-stage, non-root Next.js Dockerfile (standalone output when enabled, else
/// `next start` from the full build).
pub fn nextjs_dockerfile(path: &Path) -> String {
    let (install, run, lock) = package_manager(path);
    let prisma = path.join("prisma").is_dir();
    let copy_manifest = match lock {
        Some(l) => format!("COPY package.json {l} ./"),
        None => "COPY package.json ./".to_owned(),
    };
    let copy_prisma = if prisma {
        "\n# postinstall (prisma generate) needs the schema\nCOPY prisma ./prisma"
    } else {
        ""
    };
    let generate = if prisma {
        "npx prisma generate && "
    } else {
        ""
    };
    format!(
        r#"# syntax=docker/dockerfile:1
# Generated by GitPilot (Deploy to This PC): multi-stage, non-root, health-checked.
# Commit it if you want to keep it; GitPilot never overwrites an existing Dockerfile.
FROM {NODE_IMAGE} AS deps
WORKDIR /app
RUN apk add --no-cache libc6-compat openssl
{copy_manifest}{copy_prisma}
RUN {install}

FROM {NODE_IMAGE} AS builder
WORKDIR /app
RUN apk add --no-cache libc6-compat openssl
COPY --from=deps /app/node_modules ./node_modules
COPY . .
# Local-only build values from GitPilot (never your real secrets).
ARG DATABASE_URL
ARG AUTH_SECRET
ENV NEXT_TELEMETRY_DISABLED=1
RUN {generate}{run} build
# Next.js standalone output (next.config: output: "standalone") gives a small image;
# without it the full build is used with `next start`.
RUN mkdir -p /out && if [ -f .next/standalone/server.js ]; then \
      cp -r .next/standalone/. /out/ && mkdir -p /out/.next && cp -r .next/static /out/.next/static && \
      if [ -d public ]; then cp -r public /out/public; fi; \
    else cp -r . /out/; fi

FROM {NODE_IMAGE} AS runner
WORKDIR /app
RUN apk add --no-cache openssl && addgroup -S -g 1001 app && adduser -S -u 1001 -G app app
ENV NODE_ENV=production NEXT_TELEMETRY_DISABLED=1 PORT=3000 HOSTNAME=0.0.0.0
COPY --from=builder --chown=app:app /out ./
USER app
EXPOSE 3000
{HEALTHCHECK}
CMD ["sh", "-c", "if [ -f server.js ]; then exec node server.js; else exec npm start; fi"]
"#
    )
}

/// Node.js app with a `start` script.
pub fn node_dockerfile(path: &Path) -> String {
    let (install, run, lock) = package_manager(path);
    let copy_manifest = match lock {
        Some(l) => format!("COPY package.json {l} ./"),
        None => "COPY package.json ./".to_owned(),
    };
    format!(
        r#"# syntax=docker/dockerfile:1
# Generated by GitPilot (Deploy to This PC): non-root, health-checked.
FROM {NODE_IMAGE} AS build
WORKDIR /app
{copy_manifest}
RUN {install}
COPY . .
RUN {run} build --if-present

FROM {NODE_IMAGE} AS runner
WORKDIR /app
RUN addgroup -S -g 1001 app && adduser -S -u 1001 -G app app
ENV NODE_ENV=production PORT=3000
COPY --from=build --chown=app:app /app ./
USER app
EXPOSE 3000
{HEALTHCHECK}
CMD ["npm", "start"]
"#
    )
}

/// First `EXPOSE <port>` of a Dockerfile.
pub fn exposed_port(dockerfile: &str) -> Option<u16> {
    dockerfile.lines().find_map(|l| {
        let l = l.trim();
        let rest = l
            .strip_prefix("EXPOSE ")
            .or_else(|| l.strip_prefix("expose "))?;
        rest.split_whitespace()
            .next()?
            .split('/')
            .next()?
            .parse()
            .ok()
    })
}

fn prisma_postgres(path: &Path) -> (bool, bool) {
    let schema = read(&path.join("prisma/schema.prisma"));
    if schema.is_empty() {
        return (false, false);
    }
    let compact: String = schema.chars().filter(|c| !c.is_whitespace()).collect();
    (true, compact.contains("provider=\"postgresql\""))
}

/// Folder outside the repository for the compose file and local secrets.
fn store_dir(path: &Path) -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("io", "gitpilot", "GitPilot")
        .context("Could not identify the OS-specific data directory")?;
    Ok(dirs
        .data_local_dir()
        .join("local-deploy")
        .join(project_id(path)))
}

/// `<name>-<8 hex of the path hash>`, lowercase, compose-safe.
pub fn project_id(path: &Path) -> String {
    let name: String = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let hash = Sha256::digest(path.to_string_lossy().as_bytes());
    let hex: String = hash.iter().take(4).map(|b| format!("{b:02x}")).collect();
    let name = name.trim_matches('-');
    format!("{}-{hex}", if name.is_empty() { "app" } else { name })
}

fn compose_name(path: &Path) -> String {
    format!("gitpilot-{}", project_id(path))
}

pub fn plan(path: &Path) -> Result<LocalPlan> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dockerfile = path.join("Dockerfile");
    let has_dockerfile = dockerfile.is_file();
    let kind = project::detect(&path).ok();
    let pkg = package_json(&path);
    let is_next = kind == Some(ProjectKind::Node) && has_dep(&pkg, "next");
    let has_start = pkg["scripts"].get("start").is_some();
    let (prisma, postgres) = prisma_postgres(&path);
    let mut notes = Vec::new();
    let (supported, reason, source, generated) = if has_dockerfile {
        (true, None, "existing Dockerfile".to_owned(), None)
    } else if is_next {
        (
            true,
            None,
            "Next.js (generated)".to_owned(),
            Some(nextjs_dockerfile(&path)),
        )
    } else if kind == Some(ProjectKind::Node) && has_start {
        (
            true,
            None,
            "Node.js (generated)".to_owned(),
            Some(node_dockerfile(&path)),
        )
    } else {
        (
            false,
            Some("No Dockerfile, and not a Next.js or Node.js app with a start script. Add a Dockerfile to run it with Docker.".to_owned()),
            String::new(),
            None,
        )
    };
    let mut files = Vec::new();
    if let Some(content) = generated {
        files.push(GeneratedFile {
            path: "Dockerfile".into(),
            content,
            exists: false,
        });
    }
    if supported {
        let exists = path.join(".dockerignore").is_file();
        if !exists && has_dockerfile {
            notes.push("No .dockerignore: .env files and node_modules would be sent into the image build. GitPilot can add one.".into());
        }
        files.push(GeneratedFile {
            path: ".dockerignore".into(),
            content: DOCKERIGNORE.into(),
            exists,
        });
    }
    let port = if has_dockerfile {
        exposed_port(&read(&dockerfile)).unwrap_or(8080)
    } else {
        3000
    };
    let next_standalone = is_next.then(|| next_config(&path).is_some_and(|c| is_standalone(&c)));
    if next_standalone == Some(false) {
        notes.push("Tip: add output: \"standalone\" to next.config for a much smaller image (works without it too).".into());
    }
    let uses_env_file = path.join(".env").is_file();
    if uses_env_file {
        notes.push("Your .env (not committed) is passed to the app at runtime.".into());
    }
    if prisma && !postgres {
        notes.push("Prisma without PostgreSQL: the app uses the database from your .env.".into());
    }
    Ok(LocalPlan {
        project: name,
        supported,
        reason,
        docker: scan::docker_state(),
        source,
        has_dockerfile,
        files,
        port,
        url: format!("http://localhost:{port}"),
        next_standalone,
        prisma,
        postgres_suggested: prisma && postgres,
        uses_env_file,
        compose_file: store_dir(&path)?.join("compose.yml").display().to_string(),
        notes,
    })
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|e| anyhow::anyhow!("No OS randomness: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Local secrets, created once and kept (the database volume needs a stable password).
fn local_env(store: &Path) -> Result<(PathBuf, String, String)> {
    let file = store.join("local.env");
    let text = read(&file);
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")).map(str::to_owned))
    };
    let (password, secret) = match (get("GITPILOT_DB_PASSWORD"), get("AUTH_SECRET")) {
        (Some(p), Some(s)) if !p.is_empty() && !s.is_empty() => (p, s),
        _ => (random_hex(24)?, random_hex(32)?),
    };
    Ok((file, password, secret))
}

fn yaml_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn slash(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// The compose file GitPilot keeps outside the repository.
pub fn compose_yaml(
    path: &Path,
    store: &Path,
    port: u16,
    container_port: u16,
    postgres: bool,
    migrate: bool,
) -> String {
    let context = yaml_quote(&slash(path));
    let mut env_files = Vec::new();
    if path.join(".env").is_file() {
        env_files.push(yaml_quote(&slash(&path.join(".env"))));
    }
    env_files.push(yaml_quote(&slash(&store.join("local.env"))));
    let env_list = env_files
        .iter()
        .map(|f| format!("      - {f}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut y = format!(
        "# Generated by GitPilot (Deploy to This PC). Local only, not part of the repository.\nname: {}\nservices:\n  app:\n    build:\n      context: {context}\n      dockerfile: Dockerfile\n      args:\n        DATABASE_URL: ${{DATABASE_URL:-}}\n        AUTH_SECRET: ${{AUTH_SECRET:-}}\n    ports:\n      - '127.0.0.1:{port}:{container_port}'\n    env_file:\n{env_list}\n    restart: 'no'\n",
        compose_name(path)
    );
    if postgres {
        y.push_str(&format!(
            "    depends_on:\n      {}:\n        condition: {}\n",
            if migrate { "migrate" } else { "db" },
            if migrate {
                "service_completed_successfully"
            } else {
                "service_healthy"
            }
        ));
        if migrate {
            y.push_str(&format!(
                "  migrate:\n    build:\n      context: {context}\n      dockerfile: Dockerfile\n      target: builder\n      args:\n        DATABASE_URL: ${{DATABASE_URL:-}}\n        AUTH_SECRET: ${{AUTH_SECRET:-}}\n    command: ['npx', 'prisma', 'migrate', 'deploy']\n    env_file:\n{env_list}\n    depends_on:\n      db:\n        condition: service_healthy\n    restart: 'no'\n"
            ));
        }
        y.push_str(&format!(
            "  db:\n    image: {POSTGRES_IMAGE}\n    environment:\n      POSTGRES_USER: app\n      POSTGRES_DB: app\n    env_file:\n      - {}\n    volumes:\n      - pgdata:/var/lib/postgresql/data\n    healthcheck:\n      test: ['CMD-SHELL', 'pg_isready -U app -d app']\n      interval: 2s\n      timeout: 3s\n      retries: 30\n    restart: 'no'\nvolumes:\n  pgdata: {{}}\n",
            yaml_quote(&slash(&store.join("db.env")))
        ));
    }
    y
}

fn compose_args(path: &Path, store: &Path, extra: &[&str]) -> Vec<String> {
    let mut args = vec![
        "compose".to_owned(),
        "-f".to_owned(),
        store.join("compose.yml").display().to_string(),
        "-p".to_owned(),
        compose_name(path),
    ];
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    args
}

fn require_engine() -> Result<()> {
    match scan::docker_state() {
        DockerState::Available => Ok(()),
        DockerState::EngineDown => {
            bail!("Docker engine not running: {}.", scan::DOCKER_RESTART_HINT)
        }
        DockerState::Missing => {
            bail!("Docker is not installed. Install Docker Desktop, start it, then try again.")
        }
    }
}

/// One HTTP GET (status code, 0 = no answer).
pub fn http_status(port: u16, timeout: Duration) -> u16 {
    let Ok(mut stream) = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), timeout) else {
        return 0;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let request = format!("GET / HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return 0;
    }
    let mut head = [0u8; 64];
    let n = stream.read(&mut head).unwrap_or(0);
    let text = String::from_utf8_lossy(&head[..n]);
    text.split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0)
}

/// Poll `http://127.0.0.1:<port>/` until it answers below 500 or `limit` passes.
pub fn wait_healthy(port: u16, limit: Duration) -> u16 {
    let start = Instant::now();
    loop {
        let status = http_status(port, Duration::from_secs(5));
        if (100..500).contains(&status) || start.elapsed() >= limit {
            return status;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Build + start (confirmed), wait for container health, check HTTP.
pub fn up(ui: &dyn Ui, path: &Path, request: &UpRequest) -> Result<LocalResult> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let plan = plan(&path)?;
    if !plan.supported {
        bail!(plan.reason.unwrap_or_else(|| "Not supported".into()));
    }
    require_engine()?;
    let port = request.port.unwrap_or(plan.port);
    if port < 1024 {
        bail!("Choose a port from 1024 to 65535.");
    }
    let container_port = if plan.has_dockerfile { plan.port } else { 3000 };
    let missing: Vec<&GeneratedFile> = plan.files.iter().filter(|f| !f.exists).collect();
    let needs_dockerfile = !plan.has_dockerfile;
    if needs_dockerfile && !request.write_files {
        bail!(
            "No Dockerfile: allow GitPilot to add the generated Dockerfile (and .dockerignore) first."
        );
    }
    let postgres = request.postgres && plan.prisma;
    let migrate = postgres && plan.postgres_suggested && !plan.has_dockerfile;
    util::ask(
        ui,
        ConfirmKind::LocalDeploy,
        &format!(
            "Build and run {} with Docker on this PC at http://localhost:{port}{}? This runs the project's install and build scripts inside Docker.{}",
            plan.project,
            if postgres {
                " with a local Postgres database"
            } else {
                ""
            },
            if request.write_files && !missing.is_empty() {
                format!(
                    " GitPilot adds {} to the project (not committed).",
                    missing
                        .iter()
                        .map(|f| f.path.as_str())
                        .collect::<Vec<_>>()
                        .join(" + ")
                )
            } else {
                String::new()
            }
        ),
        request.yes,
    )?;
    let mut written = Vec::new();
    if request.write_files {
        for f in missing {
            let target = path.join(&f.path);
            if !target.exists() {
                fs::write(&target, &f.content)
                    .with_context(|| format!("Could not write {}", target.display()))?;
                written.push(f.path.clone());
            }
        }
    }
    let store = store_dir(&path)?;
    fs::create_dir_all(&store)?;
    let (env_file, password, secret) = local_env(&store)?;
    let db_url = format!("postgresql://app:{password}@db:5432/app?schema=public");
    let mut env = format!(
        "# GitPilot local-only values (this PC). Not part of the repository.\nGITPILOT_DB_PASSWORD={password}\nAUTH_SECRET={secret}\nPORT={container_port}\nHOSTNAME=0.0.0.0\n"
    );
    if postgres {
        env.push_str(&format!("DATABASE_URL={db_url}\n"));
    }
    fs::write(&env_file, env)?;
    fs::write(
        store.join("db.env"),
        format!("POSTGRES_PASSWORD={password}\n"),
    )?;
    fs::write(
        store.join("compose.yml"),
        compose_yaml(&path, &store, port, container_port, postgres, migrate),
    )?;
    let label = format!("docker compose up --build ({})", compose_name(&path));
    ui.step_started(StepKind::Docker, &label);
    let mut command = ChildCommand::new(
        ChildPurpose::LocalCi,
        "docker",
        &compose_args(
            &path,
            &store,
            &["up", "-d", "--build", "--wait", "--wait-timeout", "300"],
        )
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>(),
    )
    .cwd(Some(&path))
    .env("AUTH_SECRET", &secret);
    if postgres {
        command = command.env("DATABASE_URL", &db_url);
    } else {
        // Build-time placeholder only (no database is reachable while building).
        command = command.env(
            "DATABASE_URL",
            "postgresql://build:build@localhost:5432/build",
        );
    }
    let result = process::run(ui, &command);
    ui.step_finished(StepKind::Docker, &label, result.is_ok());
    result.context(
        "docker compose up failed: see the output above (Logs shows the app's own output).",
    )?;
    let check = format!("Health check http://localhost:{port}/");
    ui.step_started(StepKind::Docker, &check);
    let http_status = wait_healthy(port, Duration::from_secs(90));
    let healthy = (100..500).contains(&http_status);
    ui.step_finished(StepKind::Docker, &check, healthy);
    if healthy {
        ui.info(format!(
            "Running: http://localhost:{port} (HTTP {http_status})"
        ));
    } else {
        ui.warn(format!(
            "The app does not answer on http://localhost:{port} yet{}. Check Logs.",
            if http_status > 0 {
                format!(" (HTTP {http_status})")
            } else {
                String::new()
            }
        ));
    }
    Ok(LocalResult {
        url: format!("http://localhost:{port}"),
        healthy,
        http_status,
        services: status(&path).map(|s| s.services).unwrap_or_default(),
        written,
    })
}

/// `docker compose ps` of GitPilot's local project.
pub fn status(path: &Path) -> Result<LocalStatus> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let store = store_dir(&path)?;
    let port = read(&store.join("compose.yml"))
        .lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("- '127.0.0.1:")
                .and_then(|r| r.split(':').next())
                .and_then(|p| p.parse::<u16>().ok())
        })
        .unwrap_or(3000);
    let url = format!("http://localhost:{port}");
    if !store.join("compose.yml").is_file() || scan::docker_state() != DockerState::Available {
        return Ok(LocalStatus {
            running: false,
            services: vec![],
            url,
        });
    }
    let args = compose_args(&path, &store, &["ps", "--all", "--format", "json"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = process::output("docker", &args, Some(&path))?;
    let services = parse_ps(&String::from_utf8_lossy(&out.stdout));
    Ok(LocalStatus {
        running: services
            .iter()
            .any(|s| s.service == "app" && s.state == "running"),
        services,
        url,
    })
}

/// `docker compose ps --format json`: a JSON array (older) or one object per line.
pub fn parse_ps(text: &str) -> Vec<ServiceState> {
    let text = text.trim();
    let values: Vec<serde_json::Value> = if text.starts_with('[') {
        serde_json::from_str(text).unwrap_or_default()
    } else {
        text.lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    };
    values
        .iter()
        .map(|v| ServiceState {
            service: v["Service"].as_str().unwrap_or_default().to_owned(),
            state: v["State"].as_str().unwrap_or_default().to_owned(),
            health: v["Health"].as_str().unwrap_or_default().to_owned(),
        })
        .collect()
}

/// Last `tail` log lines of the local containers.
pub fn logs(path: &Path, tail: u32) -> Result<Vec<String>> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let store = store_dir(&path)?;
    if !store.join("compose.yml").is_file() {
        return Ok(vec![]);
    }
    require_engine()?;
    let tail = tail.clamp(10, 1000).to_string();
    let args = compose_args(&path, &store, &["logs", "--no-color", "--tail", &tail]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = process::output("docker", &args, Some(&path))?;
    let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    lines.extend(
        String::from_utf8_lossy(&out.stderr)
            .lines()
            .map(str::to_owned),
    );
    Ok(lines)
}

/// Stop and remove the containers (the database volume is kept).
pub fn down(ui: &dyn Ui, path: &Path) -> Result<()> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let store = store_dir(&path)?;
    if !store.join("compose.yml").is_file() {
        bail!("Not running on this PC (nothing was started by GitPilot).");
    }
    require_engine()?;
    let label = format!("docker compose down ({})", compose_name(&path));
    ui.step_started(StepKind::Docker, &label);
    let args = compose_args(&path, &store, &["down"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let r = process::interactive(ui, ChildPurpose::LocalCi, "docker", &args, Some(&path));
    ui.step_finished(StepKind::Docker, &label, r.is_ok());
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_and_ports() {
        assert!(is_standalone("const c = { output: 'standalone' }"));
        assert!(is_standalone("output : \"standalone\","));
        assert!(!is_standalone("output: 'export'"));
        assert_eq!(exposed_port("FROM x\nEXPOSE 8000/tcp\n"), Some(8000));
        assert_eq!(exposed_port("FROM x\n"), None);
        assert_eq!(
            parse_ps(
                "{\"Service\":\"app\",\"State\":\"running\",\"Health\":\"healthy\"}\n{\"Service\":\"db\",\"State\":\"running\",\"Health\":\"\"}"
            ),
            vec![
                ServiceState {
                    service: "app".into(),
                    state: "running".into(),
                    health: "healthy".into()
                },
                ServiceState {
                    service: "db".into(),
                    state: "running".into(),
                    health: "".into()
                },
            ]
        );
        assert_eq!(
            parse_ps("[{\"Service\":\"app\",\"State\":\"exited\"}]")[0].state,
            "exited"
        );
    }

    #[test]
    fn nextjs_plan_generates_non_root_healthchecked_dockerfile() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(p.join("package.json"), r#"{"scripts":{"build":"next build","start":"next start"},"dependencies":{"next":"16.0.0"}}"#).unwrap();
        fs::write(p.join("package-lock.json"), "{}").unwrap();
        fs::create_dir(p.join("prisma")).unwrap();
        fs::write(
            p.join("prisma/schema.prisma"),
            "datasource db {\n provider = \"postgresql\"\n url = env(\"DATABASE_URL\")\n}",
        )
        .unwrap();
        fs::write(p.join(".env"), "DATABASE_URL=x").unwrap();
        let plan = plan(p).unwrap();
        assert!(plan.supported);
        assert_eq!(plan.source, "Next.js (generated)");
        assert!(plan.postgres_suggested && plan.uses_env_file);
        assert_eq!(plan.next_standalone, Some(false));
        assert_eq!(plan.port, 3000);
        let docker = &plan.files[0].content;
        assert!(
            docker.contains("USER app")
                && docker.contains("HEALTHCHECK")
                && docker.contains("npm ci")
        );
        assert!(
            docker.contains("COPY package.json package-lock.json ./")
                && docker.contains("COPY prisma ./prisma")
        );
        assert!(docker.contains("npx prisma generate && npm run build"));
        assert!(docker.contains("AS builder"));
        assert!(plan.files[1].content.contains(".env\n") && !plan.files[1].exists);

        let store = dir.path().join("store");
        let y = compose_yaml(p, &store, 3001, 3000, true, true);
        assert!(y.contains("'127.0.0.1:3001:3000'"));
        assert!(y.contains("target: builder") && y.contains("prisma', 'migrate', 'deploy'"));
        assert!(y.contains("condition: service_completed_successfully"));
        assert!(y.contains(&format!("image: {POSTGRES_IMAGE}")));
        // secrets are referenced by file, never inlined
        assert!(!y.contains("POSTGRES_PASSWORD:"));
        // .env (project) first, GitPilot's local.env last (overrides DATABASE_URL)
        let env_pos = y.find("/.env'").unwrap();
        let local_pos = y.find("local.env'").unwrap();
        assert!(env_pos < local_pos);
    }

    #[test]
    fn unsupported_without_dockerfile_or_node() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("main.py"), "print(1)").unwrap();
        let plan = plan(dir.path()).unwrap();
        assert!(!plan.supported && plan.reason.is_some());
        fs::write(
            dir.path().join("Dockerfile"),
            "FROM python:3\nEXPOSE 8000\n",
        )
        .unwrap();
        let plan = super::plan(dir.path()).unwrap();
        assert!(plan.supported && plan.port == 8000 && plan.source == "existing Dockerfile");
        assert!(plan.notes.iter().any(|n| n.contains(".dockerignore")));
    }

    #[test]
    fn project_ids_are_compose_safe() {
        let id = project_id(Path::new("/x/Graphic Land_Arts"));
        assert!(id.starts_with("graphic-land_arts-"), "{id}");
        assert!(
            id.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
        );
    }

    #[test]
    fn http_status_reads_a_local_server() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
        });
        assert_eq!(http_status(port, Duration::from_secs(2)), 200);
    }
}
