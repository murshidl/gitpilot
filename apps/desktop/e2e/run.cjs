// Playwright click-through of the built web view with mocked IPC (e2e/mock-ipc.js).
// Usage (apps/desktop): npm run build && node e2e/run.cjs
// Needs the `playwright` package with Chromium (not a project dependency; CI does not run it).
const { chromium } = require("playwright");
const { spawn } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const PORT = 4179;
const ROOT = path.join(__dirname, "..");
const SHOTS = process.env.E2E_SHOTS || path.join(ROOT, "e2e", "shots");

// Default backend (runs in the page). Scenarios override handlers with page.evaluate.
function base() {
  const m = window.__mock;
  const H = m.handlers;
  window.__state = { scopes: ["gist", "read:org", "repo"] };
  const project = (name, group = "Private") => ({
    label: `${group}/${name}`,
    group,
    name,
    path: `C:\\Users\\CSS\\Documents\\GitPilotProjects\\${group}\\${name}`,
    kind: "rust",
    kind_label: "Rust",
  });
  window.__projects = [project("gitpilot-ci-demo"), project("other-app")];
  H.app_info = async () => ({ version: "0.5.1", platform: "windows", editors: [{ kind: "vs_code", name: "VS Code", program: "code.cmd" }] });
  H.auth_status = async () => ({
    gh_installed: true,
    git_installed: true,
    logged_in: true,
    user: "murshidl",
    accounts: ["murshidl"],
    scopes: window.__state.scopes,
    missing_scopes: window.__state.scopes.includes("workflow") ? [] : ["workflow"],
    structured: true,
  });
  H.projects_list = async () => window.__projects;
  H.project_ci = async () => ({ id: 1, title: "t", workflow: "GitPilot CI/CD", branch: "main", event: "push", status: "completed", conclusion: "success", created_at: new Date().toISOString(), url: "https://github.com/murshidl/x/actions/runs/1" });
  H.project_detail = async ({ path }) => ({
    path,
    kind_label: "Rust",
    is_repo: true,
    git: { directory: path, branch: "main", origin: "https://github.com/murshidl/x.git", changes: " M README.md" },
    changes: [{ status: " M", file: "README.md" }],
    github_url: "https://github.com/murshidl/x",
    has_pipeline_config: true,
    note: null,
  });
  H.runs_list = async () => [];
  H.scan_tools = async () => ({ docker: true, docker_state: "available", tools: [] });
  H.pipeline_state = async () => ({ name: "x", kind: "rust", workflow: "w", deploy_enabled: false, modified: false, unpinned: [], managed: true, marker: true, hand_edited: false });
  H.open_editor = async () => null;
  H.open_url = async () => null;
  H.open_folder = async () => null;
  H.templates_list = async () =>
    ["rust", "node-ts", "python", "static", "docker", "nextjs"].map((id) => ({
      id,
      title: id === "nextjs" ? "Next.js" : id === "rust" ? "Rust" : id,
      description: `${id} template`,
      kind: id === "nextjs" || id === "node-ts" ? "node" : id,
      requires: ["git"],
      needs_network: id === "nextjs",
    }));
  void m;
}

let failures = 0;
async function check(name, fn) {
  try {
    await fn();
    console.log(`  ok   ${name}`);
  } catch (e) {
    failures++;
    console.log(`  FAIL ${name}: ${e.message.split("\n").slice(0, 4).join(" | ")}`);
  }
}
function assert(cond, msg) {
  if (!cond) throw new Error(msg);
}

async function newPage(browser) {
  const page = await browser.newPage({ viewport: { width: 1280, height: 900 } });
  page.on("pageerror", (e) => console.log("    pageerror:", e.message));
  await page.addInitScript({ path: path.join(__dirname, "mock-ipc.js") });
  await page.addInitScript(base);
  await page.goto(`http://localhost:${PORT}/`);
  await page.waitForSelector("text=Projects");
  return page;
}
const calls = (page, cmd) => page.evaluate((c) => window.__calls.filter((x) => x.cmd === c), cmd);

async function main() {
  fs.mkdirSync(SHOTS, { recursive: true });
  const server = spawn(process.execPath, [path.join(ROOT, "node_modules/vite/bin/vite.js"), "preview", "--port", String(PORT), "--strictPort"], { cwd: ROOT, stdio: "ignore" });
  await new Promise((r) => setTimeout(r, 1500));
  const browser = await chromium.launch();
  try {
    console.log("Account: workflow scope");
    await check("missing workflow scope -> Fix runs auth_refresh with one-time code banner", async () => {
      const page = await newPage(browser);
      await page.click("button.nav:has-text('Account')");
      await page.waitForSelector("[data-testid=missing-scope]");
      await page.evaluate(() => {
        window.__mock.handlers.auth_refresh = async ({ opId }) => {
          window.__mock.emit("gitpilot://auth", { opId, code: "ABCD-1234", url: "https://github.com/login/device" });
          await window.__mock.sleep(800);
          window.__state.scopes = ["gist", "read:org", "repo", "workflow"];
          return "murshidl";
        };
      });
      await page.click("text=Fix: add workflow scope");
      await page.waitForSelector(".auth-code .code:has-text('ABCD-1234')");
      await page.screenshot({ path: path.join(SHOTS, "account-fix-code.png") });
      await page.waitForSelector("[data-testid=missing-scope]", { state: "detached" });
      const scopes = await page.textContent("[data-testid=scopes]");
      assert(scopes.includes("workflow"), `scopes: ${scopes}`);
      await page.screenshot({ path: path.join(SHOTS, "account-scopes.png") });
      await page.close();
    });

    console.log("New project wizard");
    await check("rust template -> private, publish, open in VS Code -> result with GitHub/Actions", async () => {
      const page = await newPage(browser);
      await page.evaluate(() => {
        window.__mock.handlers.project_new = async ({ opId, name, template, visibility, publish }) => {
          const ev = (event) => window.__mock.emit("gitpilot://event", { opId, event });
          ev({ type: "step_started", kind: "scaffold", label: `Write ${template} template files` });
          await window.__mock.sleep(300);
          ev({ type: "step_finished", kind: "scaffold", label: `Write ${template} template files`, ok: true });
          ev({ type: "action_pins", pins: [] });
          ev({ type: "step_started", kind: "secret_scan_staged", label: "Secret scan of staged files" });
          ev({ type: "step_finished", kind: "secret_scan_staged", label: "Secret scan of staged files", ok: true });
          ev({ type: "step_started", kind: "create_repository", label: `gh repo create murshidl/${name}` });
          await window.__mock.sleep(300);
          ev({ type: "step_finished", kind: "create_repository", label: `gh repo create murshidl/${name}`, ok: true });
          ev({ type: "step_started", kind: "push", label: "git push -u origin main" });
          ev({ type: "step_finished", kind: "push", label: "git push -u origin main", ok: true });
          window.__projects = [...window.__projects, { label: `Private/${name}`, group: "Private", name, path: `C:\\P\\Private\\${name}`, kind: "rust", kind_label: "Rust" }];
          return {
            name, path: `C:\\P\\Private\\${name}`, template, kind: "rust", visibility, files: ["Cargo.toml", "Cargo.lock", "src/main.rs", "README.md", ".gitignore", ".gitattributes", "gitpilot.toml", ".github/workflows/gitpilot.yml"],
            commit: "abc1234", workflow: "w", pins: [{ action: "actions/checkout@v7", sha: "3d3c42e5aac5ba805825da76410c181273ba90b1" }], warnings: [],
            published: publish ? { repository: `murshidl/${name}`, url: `https://github.com/murshidl/${name}`, visibility, history_scanned: true } : null,
          };
        };
      });
      await page.click("button.nav:has-text('New project')");
      await page.click("[data-template=rust]");
      await page.fill("input[placeholder=my-project]", "bad name");
      assert(await page.isDisabled("text=Create project"), "invalid name disables Create");
      await page.fill("input[placeholder=my-project]", "gitpilot-new-demo");
      await page.click("text=Public");
      await page.waitForSelector(".banner.fail:has-text('PUBLIC')");
      await page.click("text=Private (default)");
      await page.screenshot({ path: path.join(SHOTS, "new-details.png") });
      await page.click("text=Create project");
      await page.waitForSelector("[data-testid=new-result]");
      await page.screenshot({ path: path.join(SHOTS, "new-result.png") });
      const [create] = await calls(page, "project_new");
      assert(create.args.visibility === "private" && create.args.publish === true && create.args.template === "rust", JSON.stringify(create.args));
      const opened = await calls(page, "open_editor");
      assert(opened.some((c) => c.args.path.endsWith("gitpilot-new-demo")), "auto-open in VS Code");
      await page.click("[data-testid=new-result] button:has-text('Actions')");
      const urls = (await calls(page, "open_url")).map((c) => c.args.url);
      assert(urls.includes("https://github.com/murshidl/gitpilot-new-demo/actions"), urls.join());
      await page.click("text=Go to project");
      await page.waitForSelector(".project-name:has-text('Private/gitpilot-new-demo')");
      await page.close();
    });

    await check("missing scope during publish -> Fix on Account", async () => {
      const page = await newPage(browser);
      await page.evaluate(() => {
        window.__mock.handlers.project_new = async () => {
          throw { kind: "missing_scope", message: "GitHub token of @murshidl is missing the 'workflow' scope", details: { scope: "workflow", account: "murshidl" } };
        };
      });
      await page.click("button.nav:has-text('New project')");
      await page.click("[data-template=nextjs]");
      await page.fill("input[placeholder=my-project]", "web-demo");
      await page.click("text=Create project");
      await page.click("text=Fix on Account");
      await page.waitForSelector("[data-testid=missing-scope]");
      await page.close();
    });

    console.log("Add existing wizard");
    const report = (over) => ({
      path: "C:\\P\\registered\\shop", name: "shop", technology: "node", technology_label: "Next.js (Node.js / web)", framework: "Next.js",
      package_manager: "npm", lockfile: "package-lock.json", scripts: [{ name: "lint", command: "eslint" }, { name: "build", command: "next build" }],
      workflows: [{ path: ".github/workflows/ci.yml", managed: false }], dockerfile: false, compose: [],
      git: { is_repo: true, nested: false, has_commits: true, branch: "main", default_branch: "main", origin: "https://github.com/murshidl/shop.git", github_repo: "murshidl/shop", dirty: [], ahead: 0, behind: 0 },
      monorepo: [], has_gitpilot_config: false, secret_findings: [],
      checks: [
        { id: "technology", level: "ok", title: "Technology: Next.js (Node.js / web)", detail: null },
        { id: "tests", level: "warn", title: "No tests found", detail: "CI will only build and lint." },
        { id: "clean", level: "ok", title: "Working tree clean on main", detail: null },
      ],
      gitignore_suggestions: ["*.pem"], blocking: false, route: "pull_request", ...over,
    });
    await check("tracked .env shows ✗ and disables Apply; re-analyze after fix -> preview -> PR -> checks -> merge", async () => {
      const page = await newPage(browser);
      await page.evaluate((reports) => {
        const H = window.__mock.handlers;
        let n = 0;
        H["plugin:dialog|open"] = async () => "C:\\P\\shop";
        H.project_add = async () => ({ label: "registered/shop", group: "registered", name: "shop", path: "C:\\P\\registered\\shop", kind: "node", kind_label: "Node.js / web" });
        H.import_analyze = async () => reports[Math.min(n++, 1)];
        H.import_preview = async ({ mode }) => ({
          mode, route: "pull_request", config_toml: "schema_version = 1\nname = \"shop\"\n", workflow_yaml: mode === "keep" ? null : "# managed-by: gitpilot\nname: GitPilot CI/CD\n",
          writes: mode === "keep" ? ["gitpilot.toml"] : ["gitpilot.toml", ".github/workflows/gitpilot.yml"], deletions: mode === "take-over" ? [".github/workflows/ci.yml"] : [],
          branch: "gitpilot/setup", base: "main", pins: [], warnings: [],
        });
        const pr = (state, checks) => ({
          repository: "murshidl/shop", number: 12, url: "https://github.com/murshidl/shop/pull/12", state, title: "Add GitPilot CI/CD", head: "gitpilot/setup", base: "main", mergeable: "MERGEABLE",
          checks: [{ name: "GitPilot CI/CD / ci", status: checks === "pending" ? "in_progress" : "completed", conclusion: checks === "pending" ? "" : "success", url: "https://github.com/murshidl/shop/actions/runs/5" }],
          checks_state: checks,
        });
        H.import_apply = async ({ opId, mode }) => {
          const ev = (event) => window.__mock.emit("gitpilot://event", { opId, event });
          ev({ type: "step_started", kind: "branch", label: "git switch -c gitpilot/setup origin/main" });
          ev({ type: "step_finished", kind: "branch", label: "git switch -c gitpilot/setup origin/main", ok: true });
          ev({ type: "staged_files", files: ["gitpilot.toml", ".github/workflows/gitpilot.yml"] });
          const yes = await window.__mock.confirm(opId, "commit_and_push", "Commit the GitPilot setup to branch gitpilot/setup, push it and open a pull request into main?");
          if (!yes) throw { kind: "cancelled", message: "Cancelled: no changes published." };
          ev({ type: "step_started", kind: "pull_request", label: "gh pr create gitpilot/setup -> main" });
          ev({ type: "step_finished", kind: "pull_request", label: "gh pr create gitpilot/setup -> main", ok: true });
          window.__applied = mode;
          return { route: "pull_request", pr: pr("OPEN", "pending"), branch: "gitpilot/setup", base: "main", files: ["gitpilot.toml"], deletions: [], history_scanned: true };
        };
        let polls = 0;
        H.pr_status = async ({ number }) => (number === null ? null : ++polls >= 1 ? pr("OPEN", "success") : pr("OPEN", "pending"));
        H.pr_merge = async ({ opId }) => {
          const yes = await window.__mock.confirm(opId, "merge_pr", "Squash-merge PR #12 (gitpilot/setup -> main) into murshidl/shop and delete the branch?");
          if (!yes) throw { kind: "cancelled", message: "Cancelled" };
          return pr("MERGED", "success");
        };
      }, [
        report({ blocking: true, checks: [{ id: "tracked_env", level: "fail", title: "1 tracked .env file(s): .env.production", detail: "Untrack them" }] }),
        report({}),
      ]);
      await page.click("button.nav:has-text('Add existing')");
      await page.click("text=Choose folder…");
      await page.waitForSelector("[data-testid=health-report]");
      assert(await page.isDisabled("text=Next: CI mode"), "✗ disables Next/Apply");
      await page.waitForSelector(".check-fail:has-text('.env.production')");
      await page.screenshot({ path: path.join(SHOTS, "import-blocked.png") });
      await page.click("button:text-is('Re-analyze')");
      await page.waitForSelector("text=No tests found");
      // Repo already on GitHub: rules travel in the setup PR; no button that writes into the folder.
      await page.waitForSelector("[data-testid=gitignore-in-pr]");
      assert(!(await page.isVisible("text=Add rules to .gitignore")), "no fix button on the PR route");
      await page.click("text=Next: CI mode");
      await page.waitForSelector("[data-testid=proposal] >> text=+ .github/workflows/gitpilot.yml");
      await page.click("text=take-over");
      await page.waitForSelector("[data-testid=proposal] >> text=− .github/workflows/ci.yml");
      await page.click("text=side-by-side");
      await page.waitForSelector("[data-testid=proposal] >> text=managed-by: gitpilot");
      await page.screenshot({ path: path.join(SHOTS, "import-preview.png") });
      await page.click("text=Apply via pull request");
      await page.waitForSelector(".modal >> text=gitpilot.toml");
      await page.click(".modal button.primary");
      await page.waitForSelector("[data-testid=pr-card]");
      assert(await page.evaluate(() => window.__applied) === "side-by-side", "mode sent");
      await page.waitForSelector("[data-testid=pr-card] >> text=checks green", { timeout: 10000 });
      await page.screenshot({ path: path.join(SHOTS, "import-pr-green.png") });
      await page.click("text=Merge (squash)");
      await page.waitForSelector(".modal.danger-card >> text=Squash-merge PR #12");
      await page.click(".modal button.primary");
      await page.waitForSelector("[data-testid=import-done]");
      await page.screenshot({ path: path.join(SHOTS, "import-merged.png") });
      await page.close();
    });

    await check("dirty working tree -> ✗ with message, Apply disabled", async () => {
      const page = await newPage(browser);
      await page.evaluate((r) => {
        const H = window.__mock.handlers;
        H["plugin:dialog|open"] = async () => "C:\\P\\shop";
        H.project_add = async () => ({ label: "registered/shop", group: "registered", name: "shop", path: "C:\\P\\registered\\shop", kind: "node", kind_label: "Node" });
        H.import_analyze = async () => r;
      }, report({ blocking: true, checks: [{ id: "dirty", level: "fail", title: "Working tree has 2 uncommitted change(s)", detail: "Commit or stash them first." }] }));
      await page.click("button.nav:has-text('Add existing')");
      await page.click("text=Choose folder…");
      await page.waitForSelector(".check-fail:has-text('uncommitted')");
      assert(await page.isDisabled("text=Next: CI mode"), "disabled");
      await page.close();
    });

    console.log("Phase 3 regression + per-project progress");
    await check("labels Private/…, push confirm, progress kept when switching projects", async () => {
      const page = await newPage(browser);
      await page.evaluate(() => {
        window.__mock.handlers.push = async ({ opId }) => {
          const ev = (event) => window.__mock.emit("gitpilot://event", { opId, event });
          ev({ type: "step_started", kind: "stage", label: "git add -A" });
          ev({ type: "staged_files", files: ["README.md"] });
          ev({ type: "step_finished", kind: "stage", label: "git add -A", ok: true });
          const yes = await window.__mock.confirm(opId, "commit_and_push", "Commit these staged changes and push?");
          if (!yes) throw { kind: "cancelled", message: "Cancelled: no changes published." };
          ev({ type: "step_started", kind: "push", label: "git push -u origin main" });
          await new Promise((r) => (window.__releasePush = r));
          ev({ type: "step_finished", kind: "push", label: "git push -u origin main", ok: true });
          return { committed: true, branch: "main", history_scanned: true };
        };
      });
      await page.waitForSelector("h2:has-text('Private')");
      await page.click("td:has-text('gitpilot-ci-demo')");
      await page.waitForSelector(".project-name:has-text('Private/gitpilot-ci-demo')");
      await page.click("button.nav:has-text('Push & Sync')");
      await page.fill("input[placeholder='Describe the change']", "e2e");
      await page.click("button.primary:has-text('Push')");
      await page.waitForSelector(".modal >> text=README.md");
      await page.click(".modal button.primary");
      await page.waitForSelector(".step.running:has-text('Push')");
      // Switch to another project and back while the push is still running.
      await page.click("button.nav:has-text('Projects')");
      await page.click("td:has-text('other-app')");
      await page.click("button.nav:has-text('Push & Sync')");
      assert(!(await page.isVisible(".step.running:has-text('Push')")), "other project shows no foreign progress");
      await page.click("button.nav:has-text('Projects')");
      await page.click("td:has-text('gitpilot-ci-demo')");
      await page.click("button.nav:has-text('Push & Sync')");
      await page.waitForSelector(".step.running:has-text('Push')");
      await page.evaluate(() => window.__releasePush());
      await page.waitForSelector("text=Committed and pushed main");
      await page.screenshot({ path: path.join(SHOTS, "push-progress-kept.png") });
      await page.close();
    });

    await check("hand-edited workflow -> Re-sync / Eject on Overview", async () => {
      const page = await newPage(browser);
      await page.evaluate(() => {
        let managed = true;
        window.__mock.handlers.pipeline_state = async () => ({ name: "x", kind: "rust", workflow: "w", deploy_enabled: false, modified: true, unpinned: [], managed, marker: true, hand_edited: managed });
        window.__mock.handlers.pipeline_eject = async () => {
          managed = false;
          return { workflow: "w", managed: false, workflow_hash: "" };
        };
      });
      await page.click("td:has-text('gitpilot-ci-demo')");
      await page.waitForSelector("[data-testid=pipeline-state] >> text=edited by hand");
      await page.click("text=Eject (stop managing)");
      await page.click("text=Yes, stop managing");
      await page.waitForSelector("[data-testid=pipeline-state] >> text=not managed (ejected)");
      await page.close();
    });
    console.log("Servers + deploy environments");
    await check("add server -> test connection -> add uat env -> deploy uat; prod confirm is red", async () => {
      const page = await newPage(browser);
      await page.evaluate(() => {
        const H = window.__mock.handlers;
        window.__servers = [];
        window.__envs = [];
        H.servers_list = async () => window.__servers;
        H.server_add = async ({ name, server }) => {
          const entry = { name, ...server };
          window.__servers = [...window.__servers.filter((s) => s.name !== name), entry];
          return entry;
        };
        H.server_test = async ({ opId, name }) => {
          const ev = (event) => window.__mock.emit("gitpilot://event", { opId, event });
          ev({ type: "step_started", kind: "server", label: `ssh deploy@10.0.0.15 (test connection)` });
          await window.__mock.sleep(200);
          ev({ type: "step_finished", kind: "server", label: `ssh deploy@10.0.0.15 (test connection)`, ok: true });
          return { name, reachable: true, os: "Linux", arch: "x86_64", distro: "Ubuntu 24.04 LTS", docker: "28.1.1", compose: "2.35.1", curl: true, sudo_passwordless: true, deploy_dir: "writable", runners: [], problems: [] };
        };
        H.env_list = async () => window.__envs;
        H.env_add = async ({ opId, name, server, autoDeploy, approval, healthUrl }) => {
          const ev = (event) => window.__mock.emit("gitpilot://event", { opId, event });
          for (const label of ["GitHub environment " + name, "Install runner 2.330.0 on " + server]) {
            ev({ type: "step_started", kind: label.startsWith("GitHub") ? "environment" : "server", label });
            ev({ type: "step_finished", kind: label.startsWith("GitHub") ? "environment" : "server", label, ok: true });
          }
          const environment = { name, server, method: "runner", runner_label: "gitpilot-" + server, auto_deploy: autoDeploy, approval, github_environment: true, health_url: healthUrl, deploy_dir: "/opt/gitpilot" };
          window.__envs = [...window.__envs, environment];
          return { environment, repository: "murshidl/x", workflow: "w", runner: { server, repository: "murshidl/x", label: "gitpilot-" + server, version: "2.330.0", service: true }, github_values: [], compose_created: true, warnings: ["Created deploy/compose.yml: check the port mapping"] };
        };
        H.deploy_env = async ({ opId, name }) => {
          const prod = name.startsWith("prod");
          const yes = await window.__mock.confirm(opId, "deploy_environment", prod ? `Deploy main of murshidl/x to ${name} (PRODUCTION, server prod)?` : `Deploy main of murshidl/x to ${name} (server uat)?`);
          if (!yes) throw { kind: "cancelled", message: "Cancelled: no changes published." };
          return { repository: "murshidl/x", environment: name, git_ref: "main", approval: prod };
        };
      });
      await page.click("button.nav:has-text('Servers')");
      await page.fill("input[placeholder=uat]", "uat");
      await page.fill("input[placeholder*='10.0.0.15']", "10.0.0.15");
      await page.click("text=Add and test connection");
      await page.waitForSelector("[data-testid=check-uat] >> text=ready for deployments");
      await page.screenshot({ path: path.join(SHOTS, "servers.png") });
      // Deploy screen of a project
      await page.click("button.nav:has-text('Projects')");
      await page.click("td:has-text('gitpilot-ci-demo')");
      await page.click("button.nav:has-text('Deploy')");
      await page.waitForSelector("text=No environments yet");
      await page.click("text=Connect and add uat");
      await page.waitForSelector("[data-testid=env-added] >> text=uat connected to uat");
      const [add] = await calls(page, "env_add");
      assert(add.args.autoDeploy === false && add.args.approval === false && add.args.server === "uat", JSON.stringify(add.args));
      await page.waitForSelector("[data-testid=environments] >> text=on Deploy (you confirm)");
      await page.screenshot({ path: path.join(SHOTS, "deploy-env-added.png") });
      await page.click("[data-testid=environments] button:has-text('Deploy')");
      await page.waitForSelector(".modal >> text=Deploy main of murshidl/x to uat");
      assert(!(await page.isVisible(".modal.danger-card")), "uat confirm is not red");
      await page.click(".modal button.primary");
      await page.waitForSelector("[data-testid=deploy-dispatched]");
      // prod: approval default, red confirm
      const nameInput = page.locator(".card:has-text('Add environment') input").first();
      await nameInput.fill("prod");
      assert(await page.locator("label:has-text('Require my approval') input").isChecked(), "prod defaults to approval");
      await page.click("text=Connect and add prod");
      await page.waitForSelector("[data-testid=environments] >> text=production");
      await page.click("[data-testid=environments] tr:has-text('prod') button:has-text('Deploy')");
      await page.waitForSelector(".modal.danger-card >> text=PRODUCTION");
      await page.screenshot({ path: path.join(SHOTS, "deploy-prod-confirm.png") });
      await page.click(".modal button:has-text('Cancel')");
      await page.close();
    });

    console.log("Branches + pull requests");
    await check("set up develop -> feature branch -> PR into develop -> merge when green -> release PR", async () => {
      const page = await newPage(browser);
      await page.evaluate(() => {
        const H = window.__mock.handlers;
        const ev = (opId, kind, label) => {
          window.__mock.emit("gitpilot://event", { opId, event: { type: "step_started", kind, label } });
          window.__mock.emit("gitpilot://event", { opId, event: { type: "step_finished", kind, label, ok: true } });
        };
        const br = (name, extra = {}) => ({ name, local: true, remote: true, current: false, ahead: 0, behind: 0, last_commit: "abc1234 init (1 minute ago)", protected: name === "main" || name === "develop", ...extra });
        window.__b = { current: "main", default_branch: "main", has_develop: false, branches: [br("main", { current: true })], dirty: [] };
        window.__prs = [];
        const setCurrent = (n) => {
          window.__b.current = n;
          window.__b.branches = window.__b.branches.map((b) => ({ ...b, current: b.name === n }));
        };
        H.branches_list = async () => window.__b;
        H.prs_list = async () => window.__prs;
        H.branches_fetch = async () => window.__b;
        H.develop_setup = async ({ opId }) => {
          ev(opId, "branch", "Create develop from origin/main");
          window.__b.has_develop = true;
          window.__b.branches.push(br("develop"));
          setCurrent("develop");
          return { created: true, protected: false, notes: ["main protection needs GitHub Pro/Team for private repositories: release through pull requests anyway."] };
        };
        H.branch_create = async ({ opId, name, from }) => {
          ev(opId, "branch", `Create ${name} from ${from}`);
          window.__b.branches.push(br(name));
          setCurrent(name);
          return br(name, { current: true });
        };
        H.branch_switch = async ({ name }) => setCurrent(name);
        H.pr_open = async ({ opId, base }) => {
          ev(opId, "pull_request", "Open pull request");
          const head = window.__b.current;
          const n = head === "develop" ? 8 : 7;
          const pr = { number: n, url: `https://github.com/murshidl/x/pull/${n}`, state: "OPEN", title: head === "develop" ? "Release: develop → main" : head, head, base, mergeable: "MERGEABLE", checks_state: "pending", checks: [{ name: "GitPilot CI/CD / ci", status: "in_progress", conclusion: "", url: "u" }] };
          window.__prs = [...window.__prs, pr];
          return pr;
        };
        H.pr_merge_branch = async ({ opId, number }) => {
          const pr = window.__prs.find((p) => p.number === number);
          const release = pr.base === "main";
          const yes = await window.__mock.confirm(opId, "merge_pr", `Merge PR #${number} (${pr.head} → ${pr.base}) with a ${release ? "merge commit" : "squash"}?`);
          if (!yes) throw { kind: "cancelled", message: "Cancelled." };
          window.__prs = window.__prs.filter((p) => p.number !== number);
          if (!release) window.__b.branches = window.__b.branches.filter((b) => b.name !== pr.head);
          setCurrent(pr.base);
          return { pr: { ...pr, state: "MERGED" }, method: release ? "merge" : "squash", branch_deleted: !release, local_updated: true };
        };
      });
      await page.click("td:has-text('gitpilot-ci-demo')");
      await page.click("button.nav:has-text('Branches')");
      await page.waitForSelector("[data-testid=no-develop]");
      await page.click("text=Set up develop");
      await page.waitForSelector("text=needs GitHub Pro/Team");
      await page.waitForSelector("[data-testid=branches] >> text=● develop");
      await page.fill(".card:has-text('New branch') input", "feature/login");
      await page.click("text=Create and push");
      await page.waitForSelector("[data-testid=branches] >> text=● feature/login");
      const [create] = await calls(page, "branch_create");
      assert(create.args.from === "develop" && create.args.push === true, JSON.stringify(create.args));
      const base = await page.inputValue("[data-testid=pr-into]");
      assert(base === "develop", `feature PR base defaults to develop, got ${base}`);
      await page.click("text=Open pull request");
      await page.waitForSelector("[data-testid=pr-7]");
      assert(await page.isDisabled("[data-testid=pr-7] button:has-text('Merge')"), "merge disabled while checks run");
      await page.evaluate(() => {
        window.__prs = window.__prs.map((p) => ({ ...p, checks_state: "success", checks: [{ ...p.checks[0], status: "completed", conclusion: "success" }] }));
      });
      await page.click("button:has-text('Fetch from GitHub')");
      await page.waitForSelector("[data-testid=pr-7] button:has-text('Merge'):not([disabled])");
      await page.screenshot({ path: path.join(SHOTS, "branches-pr-green.png") });
      await page.click("[data-testid=pr-7] button:has-text('Merge')");
      await page.waitForSelector(".modal >> text=squash");
      await page.click(".modal button.primary");
      await page.waitForSelector("[data-testid=merged] >> text=branch deleted");
      await page.waitForSelector("[data-testid=merged] button:has-text('Deploy to UAT')");
      // Release PR: develop -> main
      const base2 = await page.inputValue("[data-testid=pr-into]");
      assert(base2 === "main", `release PR base defaults to main, got ${base2}`);
      await page.click("text=Open pull request");
      await page.waitForSelector("[data-testid=pr-8] >> text=Release");
      await page.screenshot({ path: path.join(SHOTS, "branches-release.png") });
      await page.close();
    });

    await check("re-opening a project with an open setup PR jumps to that PR (no second apply)", async () => {
      const page = await newPage(browser);
      await page.evaluate((rep) => {
        const H = window.__mock.handlers;
        H["plugin:dialog|open"] = async () => "C:\\P\\shop";
        H.project_add = async () => ({ label: "Public/shop", group: "Public", name: "shop", path: "C:\\P\\Public\\shop", kind: "node", kind_label: "Node" });
        H.import_analyze = async () => rep;
        H.pr_status = async ({ number }) =>
          number === null || number === 12
            ? { repository: "murshidl/shop", number: 12, url: "https://github.com/murshidl/shop/pull/12", state: "OPEN", title: "Add GitPilot CI/CD", head: "gitpilot/setup", base: "main", mergeable: "MERGEABLE", checks: [{ name: "GitPilot CI/CD / ci", status: "completed", conclusion: "success", url: "u" }], checks_state: "success" }
            : null;
      }, report({}));
      await page.click("button.nav:has-text('Add existing')");
      await page.click("text=Choose folder…");
      await page.waitForSelector("text=Pull request #12");
      assert(!(await page.isVisible("button:has-text('Next: CI mode')")), "no second apply");
      assert(await page.isEnabled("button:has-text('Merge')"), "merge enabled");
      await page.close();
    });

    console.log("Folder not on GitHub");
    await check("Actions shows 'not on GitHub' (no git error) -> Publish -> .env fix -> choose Public -> red confirm", async () => {
      const page = await newPage(browser);
      await page.evaluate(() => {
        const H = window.__mock.handlers;
        const gla = { label: "registered/graphic-land-arts", group: "registered", name: "graphic-land-arts", path: "C:\\Work\\graphic-land-arts", kind: "node", kind_label: "Node.js / web" };
        window.__projects = [...window.__projects, gla];
        const base = H.project_ci;
        H.project_ci = async (a) => (a.path === gla.path ? { on_github: false, has_workflow: false, run: null } : base(a));
        H.runs_list = async (a) => {
          if (a.path === gla.path) throw { kind: "other", message: "Not a Git repository. Run 'gitpilot publish' first" };
          return [];
        };
        let fixed = false;
        H.import_fix_gitignore = async () => {
          fixed = true;
          return [".env", ".env.*", "!.env.example", "*.pem"];
        };
        H.import_analyze = async () => ({
          path: gla.path, name: gla.name, technology: "node", technology_label: "Next.js (Node.js / web)", framework: "Next.js", package_manager: "npm", lockfile: "package-lock.json",
          scripts: [], workflows: [], dockerfile: false, compose: [], monorepo: [], has_gitpilot_config: false, secret_findings: [],
          git: { is_repo: false, nested: false, has_commits: false, branch: null, default_branch: null, origin: null, github_repo: null, dirty: [], ahead: 0, behind: 0 },
          checks: [
            { id: "no_git", level: "warn", title: "Not a Git repository", detail: null },
            ...(fixed ? [] : [{ id: "tracked_env", level: "fail", title: "2 not ignored .env file(s): .env, .env.local", detail: "They would be uploaded" }]),
          ],
          gitignore_suggestions: fixed ? [] : [".env", ".env.*", "!.env.example", "*.pem"],
          blocking: !fixed, route: "publish",
        });
        H.import_preview = async ({ mode }) => ({ mode, route: "publish", config_toml: "schema_version = 1\n", workflow_yaml: "# managed-by: gitpilot\n", writes: ["gitpilot.toml", ".github/workflows/gitpilot.yml"], deletions: [], branch: null, base: "main", pins: [], warnings: [] });
        H.import_apply = async ({ opId, visibility }) => {
          const yes = await window.__mock.confirm(opId, "public_repository", "Create a PUBLIC repository murshidl/graphic-land-arts? Anyone on the internet will be able to read it.");
          if (!yes) throw { kind: "cancelled", message: "Cancelled: no changes published." };
          return { route: "publish", result: { repository: `murshidl/graphic-land-arts (${visibility})` }, files: [] };
        };
      });
      await page.click("button.nav:has-text('Projects')");
      await page.click(".content > div:not(.hidden) button:text-is('Refresh')");
      await page.click("td:has-text('graphic-land-arts')");
      await page.waitForSelector("[data-testid=publish-banner]");
      await page.click("button.nav:has-text('Actions')");
      await page.waitForSelector("[data-testid=not-on-github]:visible");
      assert(!(await page.isVisible("text=Not a Git repository")), "raw git error must not show");
      await page.screenshot({ path: path.join(SHOTS, "not-on-github.png") });
      await page.click("[data-testid=not-on-github]:visible button:has-text('Publish to GitHub')");
      await page.waitForSelector("[data-testid=health-report]");
      assert(await page.isDisabled("button:has-text('Next: CI mode')"), ".env not ignored blocks");
      await page.screenshot({ path: path.join(SHOTS, "import-env-not-ignored.png") });
      await page.click("text=Add rules to .gitignore and re-analyze");
      await page.waitForSelector("[data-testid=gitignore-added] >> text=!.env.example");
      await page.click("button:has-text('Next: CI mode'):not([disabled])");
      await page.waitForSelector("[data-testid=visibility]");
      assert(await page.isVisible("button:has-text('Publish as private repository')"), "private is the default");
      await page.click("[data-testid=visibility] label:has-text('Public')");
      await page.click("button:has-text('Publish as PUBLIC repository')");
      await page.waitForSelector(".modal.danger-card >> text=PUBLIC");
      await page.screenshot({ path: path.join(SHOTS, "publish-public-confirm.png") });
      await page.click(".modal button.primary");
      await page.waitForSelector("[data-testid=import-done] >> text=(public)");
      const [apply] = await calls(page, "import_apply");
      assert(apply.args.visibility === "public", JSON.stringify(apply.args));
      await page.close();
    });

    console.log("v0.5.1: CI failure details");
    await check("failed run -> Why it failed -> step, hint, Open in VS Code at the line", async () => {
      const page = await newPage(browser);
      await page.evaluate(() => {
        const H = window.__mock.handlers;
        H.runs_list = async () => [
          { id: 91, title: "break test", workflow: "GitPilot CI/CD", branch: "feature/fail", event: "push", status: "completed", conclusion: "failure", created_at: new Date().toISOString(), url: "https://github.com/murshidl/x/actions/runs/91" },
          { id: 90, title: "ok", workflow: "GitPilot CI/CD", branch: "main", event: "push", status: "completed", conclusion: "success", created_at: new Date().toISOString(), url: "https://github.com/murshidl/x/actions/runs/90" },
        ];
        H.run_failure = async ({ runId }) => ({
          run_id: runId, url: "https://github.com/murshidl/x/actions/runs/91", workflow: "GitPilot CI/CD", branch: "feature/fail", conclusion: "failure",
          jobs: [{ name: "ci", conclusion: "failure", url: "u", steps: [{ number: 6, name: "Test", conclusion: "failure" }] }],
          lines: [{ job: "ci", step: "Test", text: "thread 'tests::adds' panicked at src/lib.rs:12:9:" }, { job: "ci", step: "Test", text: "Error: Process completed with exit code 101." }],
          total_lines: 230,
          locations: [{ file: "src/lib.rs", line: 12, column: 9, message: "thread 'tests::adds' panicked at src/lib.rs:12:9:", exists: true }, { file: "gone.rs", line: 1, column: null, message: "x", exists: false }],
          hints: [{ id: "trivy", title: "Trivy HIGH: tmp CVE-2026-44705", detail: "Upgrade tmp 0.2.3 → 0.2.4 …", url: "https://github.com/advisories?query=CVE-2026-44705" }],
        });
      });
      await page.click("td:has-text('gitpilot-ci-demo')");
      await page.click("button.nav:has-text('Actions')");
      await page.waitForSelector("[data-testid=why-91]");
      assert(!(await page.isVisible("[data-testid=why-90]")), "no failure button on green runs");
      await page.click("[data-testid=why-91]");
      await page.waitForSelector("[data-testid=run-failure] >> text=step 6: Test");
      await page.waitForSelector("[data-testid=hint-trivy]");
      assert(await page.isVisible("[data-testid=failure-locations] >> text=not in this checkout"), "missing files are not openable");
      await page.screenshot({ path: path.join(SHOTS, "actions-why-failed.png") });
      await page.click("[data-testid=failure-locations] button:has-text('Open in VS Code')");
      const [open] = await calls(page, "open_editor");
      assert(open.args.file === "src/lib.rs" && open.args.line === 12, JSON.stringify(open.args));
      await page.click("[data-testid=hint-trivy] button:has-text('Advisory')");
      const urls = (await calls(page, "open_url")).map((c) => c.args.url);
      assert(urls.includes("https://github.com/advisories?query=CVE-2026-44705"), urls.join());
      await page.close();
    });

    console.log("v0.5.1: Stop tracking + line endings + stderr");
    await check("Push & Sync: stop tracking .env -> diff + history warning -> confirm -> committed", async () => {
      const page = await newPage(browser);
      await page.evaluate(() => {
        const H = window.__mock.handlers;
        const base = H.project_detail;
        H.project_detail = async (a) => ({ ...(await base(a)), changes: [{ status: " M", file: "README.md" }, { status: " M", file: "src/main.rs" }], eol_only: ["src/main.rs"] });
        H.import_fix_line_endings = async () => "* text=auto eol=lf";
        H.untrack_suggestions = async () => [{ path: ".env", kind: "env", files: 1 }, { path: "node_modules", kind: "build_output", files: 1200 }];
        H.untrack_search = async () => ["test-secret.txt"];
        H.untrack_plan = async ({ items }) => ({ items, files: items, file_count: items.length, rules: items.map((i) => (i === ".env" ? ".env" : `/${i}`)), gitignore_diff: "--- a/.gitignore\n+++ b/.gitignore\n" + items.map((i) => `+${i}`).join("\n"), on_github: true, sensitive: items.filter((i) => i === ".env") });
        H.untrack_apply = async ({ opId, items }) => {
          const ev = (event) => window.__mock.emit("gitpilot://event", { opId, event });
          ev({ type: "step_started", kind: "untrack", label: "git rm -r --cached" });
          ev({ type: "step_finished", kind: "untrack", label: "git rm -r --cached", ok: true });
          ev({ type: "child_output", program: "git", line: "warning: in the working copy of '.gitignore', CRLF will be replaced by LF the next time Git touches it", stderr: true });
          ev({ type: "staged_files", files: items.map((i) => `${i} (stays on disk)`) });
          const yes = await window.__mock.confirm(opId, "stop_tracking", `Stop tracking ${items.length} file(s) (they stay on this PC), add 1 .gitignore rule(s) and commit?`);
          if (!yes) {
            ev({ type: "unstaged" });
            throw { kind: "cancelled", message: "Cancelled." };
          }
          ev({ type: "step_started", kind: "commit", label: "Stop tracking" });
          ev({ type: "step_finished", kind: "commit", label: "Stop tracking", ok: true });
          return { committed: true, file_count: items.length, rules: [".env"], commit: "abc1234", on_github: true, sensitive: [".env"] };
        };
      });
      await page.click("td:has-text('gitpilot-ci-demo')");
      await page.click("button.nav:has-text('Push & Sync')");
      await page.waitForSelector("li:has-text('src/main.rs') >> text=line endings only");
      await page.click("[data-testid=eol-only] button");
      await page.waitForSelector("[data-testid=eol-only] >> text=* text=auto eol=lf");
      await page.click("[data-testid=untrack-suggestions] button:has-text('.env')");
      await page.waitForSelector("[data-testid=untrack-plan] >> text=+.env");
      await page.waitForSelector("[data-testid=untrack-history] >> text=Rotate the secrets in .env");
      await page.fill("[data-testid=stop-tracking] input[placeholder*='e.g. .env']", "secret");
      await page.click("text=+ test-secret.txt");
      await page.waitForSelector("[data-testid=untrack-selected] >> text=test-secret.txt");
      await page.screenshot({ path: path.join(SHOTS, "stop-tracking-plan.png") });
      await page.click("text=Stop tracking and commit");
      await page.waitForSelector(".modal >> text=they stay on this PC");
      await page.waitForSelector(".modal >> text=.env (stays on disk)");
      await page.click(".modal button.primary");
      await page.waitForSelector("[data-testid=untrack-done] >> text=abc1234");
      const [apply] = await calls(page, "untrack_apply");
      assert(JSON.stringify(apply.args.items) === JSON.stringify([".env", "test-secret.txt"]), JSON.stringify(apply.args));
      // git's informational stderr line is not red.
      const crlfClass = await page.getAttribute("[data-testid=stop-tracking] .log .line:has-text('CRLF will be replaced')", "class");
      assert(!crlfClass.includes("err"), `stderr info line styled ${crlfClass}`);
      await page.screenshot({ path: path.join(SHOTS, "stop-tracking-done.png") });
      await page.close();
    });

    console.log("v0.5.1: update from develop, conflicts, PR From, merged branch");
    await check("update from develop -> conflict list -> VS Code -> Continue; Abort restores; PR From other branch; delete merged copy", async () => {
      const page = await newPage(browser);
      await page.evaluate(() => {
        const H = window.__mock.handlers;
        const ev = (opId, kind, label, ok = true) => {
          window.__mock.emit("gitpilot://event", { opId, event: { type: "step_started", kind, label } });
          window.__mock.emit("gitpilot://event", { opId, event: { type: "step_finished", kind, label, ok } });
        };
        const br = (name, extra = {}) => ({ name, local: true, remote: true, current: false, ahead: 0, behind: 0, last_commit: "abc1234 x (1 minute ago)", protected: name === "main" || name === "develop", gone: false, ...extra });
        window.__b = {
          current: "feature/x", default_branch: "main", has_develop: true, dirty: [],
          branches: [br("main"), br("develop"), br("feature/x", { current: true }), br("feature/side", { remote: false, ahead: 1 }), br("feature/done", { remote: false, gone: true, ahead: 2 })],
        };
        window.__op = null;
        H.branches_list = async () => window.__b;
        H.prs_list = async () => [];
        H.update_info = async () => ({ in_progress: window.__op, rebase: { allowed: true, pushed: true, reason: null } });
        H.branch_update = async ({ opId, base, mode }) => {
          ev(opId, "update", `git ${mode} origin/${base}`, false);
          window.__op = { kind: mode, conflicted: ["src/app.ts"], branch: "feature/x" };
          return { state: "conflicts", mode, branch: "feature/x", base, incoming: 1, conflicted: ["src/app.ts"], needs_force_push: false };
        };
        H.branch_continue = async ({ opId }) => {
          ev(opId, "update", "git commit --no-edit (merge)");
          window.__op = null;
          return { state: "updated", mode: "merge", branch: "feature/x", base: "", incoming: 0, conflicted: [], needs_force_push: false };
        };
        H.branch_abort = async ({ opId }) => {
          ev(opId, "update", "git merge --abort");
          window.__op = null;
          return "merge";
        };
        H.branch_push = async () => "feature/x";
        H.pr_open = async ({ base, head }) => ({ number: 9, url: "https://github.com/murshidl/x/pull/9", state: "OPEN", title: head, head, base, mergeable: "MERGEABLE", checks_state: "pending", checks: [] });
        H.branch_delete_local = async ({ opId, name }) => {
          const yes = await window.__mock.confirm(opId, "delete_branch", `Delete the local copy of ${name}? Its work is on GitHub (merged); nothing else changes.`);
          if (!yes) throw { kind: "cancelled", message: "Cancelled." };
          window.__b.branches = window.__b.branches.filter((b) => b.name !== name);
        };
      });
      await page.click("td:has-text('gitpilot-ci-demo')");
      await page.click("button.nav:has-text('Branches')");
      await page.waitForSelector("[data-testid='sync-feature/done'] >> text=merged on GitHub / deleted remotely");
      assert((await page.textContent("[data-testid='sync-feature/side']")).includes("not pushed"), "unpushed stays 'not pushed'");
      await page.screenshot({ path: path.join(SHOTS, "branches-merged-gone.png") });
      // Update from develop with a conflict, then Abort.
      assert((await page.inputValue("[data-testid=update-from] select")) === "develop", "base defaults to develop");
      await page.click("[data-testid=update-from] button:has-text('Update from develop')");
      await page.waitForSelector("[data-testid=conflicts] >> text=src/app.ts");
      await page.click("[data-testid=conflicts] button:has-text('Open in VS Code')");
      const [open] = await calls(page, "open_editor");
      assert(open.args.file === "src/app.ts", JSON.stringify(open.args));
      await page.screenshot({ path: path.join(SHOTS, "update-conflicts.png") });
      await page.click("[data-testid=conflicts] button:has-text('Abort')");
      await page.waitForSelector("[data-testid=aborted]");
      await page.waitForSelector("[data-testid=conflicts]", { state: "detached" });
      // Again: resolve -> Continue -> Push branch.
      await page.click("[data-testid=update-from] button:has-text('Update from develop')");
      await page.waitForSelector("[data-testid=conflicts]");
      await page.click("[data-testid=conflicts] button:has-text('Continue')");
      await page.waitForSelector("[data-testid=updated]");
      await page.click("[data-testid=updated] button:has-text('Push branch')");
      // PR from a non-current branch: target follows (feature -> develop).
      await page.selectOption("[data-testid=pr-from]", "feature/side");
      assert((await page.inputValue("[data-testid=pr-into]")) === "develop", "feature PR into develop");
      await page.click("[data-testid=pr-form] button:has-text('Open pull request')");
      await page.waitForFunction(() => window.__calls.some((c) => c.cmd === "pr_open"));
      const [pr] = await calls(page, "pr_open");
      assert(pr.args.head === "feature/side" && pr.args.base === "develop", JSON.stringify(pr.args));
      await page.selectOption("[data-testid=pr-from]", "develop");
      assert((await page.inputValue("[data-testid=pr-into]")) === "main", "develop PR into main");
      // Delete the merged local copy (confirmed).
      await page.click("tr:has-text('feature/done') button:has-text('Delete local copy')");
      await page.waitForSelector(".modal >> text=Delete the local copy of feature/done");
      await page.click(".modal button.primary");
      await page.waitForSelector("[data-testid='sync-feature/done']", { state: "detached" });
      const body = await page.textContent("body");
      assert(!body.includes("Create setup branch"), "no misleading step label");
      await page.close();
    });

    console.log("v0.5.1: Deploy to This PC");
    await check("plan -> Deploy to This PC (confirm) -> healthy -> Logs -> Stop; engine down banner", async () => {
      const page = await newPage(browser);
      await page.evaluate(() => {
        const H = window.__mock.handlers;
        window.__running = false;
        H.env_list = async () => [];
        H.servers_list = async () => [];
        H.local_plan = async () => ({
          project: "gitpilot-ci-demo", supported: true, reason: null, docker: window.__engine ?? "available", source: "Next.js (generated)", has_dockerfile: false,
          files: [{ path: "Dockerfile", content: "FROM node:22-alpine AS deps\nUSER app\nHEALTHCHECK …", exists: false }, { path: ".dockerignore", content: ".env\n", exists: false }],
          port: 3000, url: "http://localhost:3000", next_standalone: false, prisma: true, postgres_suggested: true, uses_env_file: true, compose_file: "C:\\Users\\CSS\\AppData\\Local\\gitpilot\\GitPilot\\data\\local-deploy\\x\\compose.yml", notes: ["Tip: add output: \"standalone\""],
        });
        H.local_status = async () => ({ running: window.__running, services: window.__running ? [{ service: "app", state: "running", health: "healthy" }, { service: "db", state: "running", health: "healthy" }] : [], url: "http://localhost:3000" });
        H.local_up = async ({ opId, postgres, writeFiles, port }) => {
          const yes = await window.__mock.confirm(opId, "local_deploy", `Build and run gitpilot-ci-demo with Docker on this PC at http://localhost:${port}${postgres ? " with a local Postgres database" : ""}?`);
          if (!yes) throw { kind: "cancelled", message: "Cancelled." };
          window.__mock.emit("gitpilot://event", { opId, event: { type: "step_started", kind: "docker", label: "docker compose up --build" } });
          window.__mock.emit("gitpilot://event", { opId, event: { type: "child_output", program: "docker", line: " Container gitpilot-x-app-1  Healthy", stderr: true } });
          window.__mock.emit("gitpilot://event", { opId, event: { type: "step_finished", kind: "docker", label: "docker compose up --build", ok: true } });
          window.__running = true;
          return { url: `http://localhost:${port}`, healthy: true, http_status: 200, services: [], written: writeFiles ? ["Dockerfile", ".dockerignore"] : [] };
        };
        H.local_logs = async () => ["app-1  | ▲ Next.js 16", "app-1  | ✓ Ready in 120ms"];
        H.local_down = async () => {
          window.__running = false;
        };
      });
      await page.click("td:has-text('gitpilot-ci-demo')");
      await page.click("button.nav:has-text('Deploy')");
      await page.waitForSelector("[data-testid=local-deploy] >> text=Next.js (generated)");
      assert(await page.locator("[data-testid=local-deploy] label:has-text('Local Postgres') input").isChecked(), "postgres suggested for Prisma+PostgreSQL");
      await page.click("[data-testid=local-deploy] button:has-text('Deploy to This PC')");
      await page.waitForSelector(".modal >> text=with a local Postgres database");
      await page.click(".modal button.primary");
      await page.waitForSelector("[data-testid=local-result] >> text=Running and healthy: http://localhost:3000 (HTTP 200)");
      await page.waitForSelector("[data-testid=local-services] >> text=healthy");
      const [up] = await calls(page, "local_up");
      assert(up.args.postgres === true && up.args.writeFiles === true && up.args.port === 3000, JSON.stringify(up.args));
      await page.click("[data-testid=local-deploy] button:has-text('Logs')");
      await page.waitForSelector("text=Ready in 120ms");
      await page.screenshot({ path: path.join(SHOTS, "deploy-this-pc.png") });
      await page.click("[data-testid=local-deploy] button:text-is('Stop')");
      await page.waitForSelector("[data-testid=local-deploy] .badge:has-text('stopped')");
      await page.evaluate(() => (window.__engine = "engine_down"));
      await page.click("[data-testid=local-deploy] button:has-text('Refresh')");
      await page.waitForSelector("[data-testid=engine-down] >> text=wsl --shutdown");
      assert(await page.isDisabled("[data-testid=local-deploy] button:has-text('Deploy to This PC')"), "disabled while engine down");
      await page.close();
    });

    console.log("v0.5.1: Remove from GitPilot, empty repo, build output");
    await check("workspace project -> Remove from GitPilot; empty GitHub repo -> ✗ + Publish into it; build output -> Stop tracking", async () => {
      const page = await newPage(browser);
      await page.evaluate(() => {
        const H = window.__mock.handlers;
        H.project_remove = async ({ path }) => {
          window.__projects = window.__projects.filter((p) => p.path !== path);
          return "private/other-app";
        };
        H["plugin:dialog|open"] = async () => "C:\\P\\Private\\qr-code";
        H.project_add = async () => ({ label: "Private/qr-code", group: "Private", name: "qr-code", path: "C:\\P\\Private\\qr-code", kind: "static", kind_label: "Static HTML" });
        H.import_analyze = async () => ({
          path: "C:\\P\\Private\\qr-code", name: "qr-code", technology: "static", technology_label: "Static HTML", framework: null, package_manager: null, lockfile: null,
          scripts: [], workflows: [], dockerfile: false, compose: [], monorepo: [], has_gitpilot_config: false, secret_findings: [],
          git: { is_repo: true, nested: false, has_commits: false, branch: "main", default_branch: null, origin: "https://github.com/murshidl/qr-code.git", github_repo: "murshidl/qr-code", dirty: ["?? index.html"], ahead: null, behind: null, remote_empty: true, line_ending_files: [] },
          checks: [
            { id: "origin", level: "ok", title: "origin: murshidl/qr-code", detail: null },
            { id: "empty_repo", level: "fail", title: "GitHub repository murshidl/qr-code is empty (no branches)", detail: "Use “Publish into it”" },
            { id: "build_output_tracked", level: "warn", title: "Build output committed: dist (3 files)", detail: null },
          ],
          gitignore_suggestions: [], tracked_build_output: [{ path: "dist", kind: "build_output", files: 3 }], blocking: false, route: "publish_into",
        });
        H.untrack_suggestions = async () => [];
        H.untrack_plan = async ({ items }) => ({ items, files: ["dist/a.js"], file_count: 3, rules: ["dist/"], gitignore_diff: "+dist/", on_github: false, sensitive: [] });
        H.import_preview = async ({ mode }) => ({ mode, route: "publish_into", config_toml: "schema_version = 1\n", workflow_yaml: "# managed-by: gitpilot\n", writes: ["gitpilot.toml"], deletions: [], branch: "gitpilot/setup", base: null, pins: [], warnings: [] });
        H.import_apply = async ({ opId }) => {
          const yes = await window.__mock.confirm(opId, "publish", "Commit these staged files and push them as the first branch of murshidl/qr-code?");
          if (!yes) throw { kind: "cancelled", message: "Cancelled." };
          return { route: "publish_into", repository: "murshidl/qr-code", branch: "main", history_scanned: true, files: ["gitpilot.toml"] };
        };
      });
      // Remove a workspace (Private) project: folder kept.
      await page.click("tr:has-text('other-app') button[title*='Remove from GitPilot']");
      await page.click("[data-testid=remove-other-app]");
      await page.waitForSelector("td:has-text('other-app')", { state: "detached" });
      // Empty repo import.
      await page.click("button.nav:has-text('Add existing')");
      await page.click("text=Choose folder…");
      await page.waitForSelector("[data-testid=health-report] .check-fail >> text=is empty");
      await page.waitForSelector("[data-testid=publish-into-note]");
      await page.waitForSelector("[data-testid=build-output] [data-testid=untrack-plan] >> text=+dist/");
      await page.screenshot({ path: path.join(SHOTS, "import-empty-repo.png") });
      await page.click("button:has-text('Next: CI mode'):not([disabled])");
      await page.click("button:has-text('Publish into it')");
      await page.waitForSelector(".modal >> text=first branch of murshidl/qr-code");
      await page.click(".modal button.primary");
      await page.waitForSelector("[data-testid=import-done] >> text=Pushed main into murshidl/qr-code");
      await page.close();
    });
  } finally {
    await browser.close();
    server.kill();
  }
  console.log(failures ? `\n${failures} FAILED` : "\nAll e2e checks passed");
  process.exit(failures ? 1 : 0);
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
