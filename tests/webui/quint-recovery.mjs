// Recovery from mismatches found by the final Quint check, through the production daemon,
// WebUI and CLI. The agent, Git remote and `gh` are local stand-ins.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { appendFileSync, existsSync, readFileSync, writeFileSync } from 'node:fs';
import { mkdir, mkdtemp, readFile, readdir, realpath, rename, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { basename, delimiter, join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';
import { loginWebUi, waitForWebUiLogin } from './auth.mjs';

const alive = pid => { try { process.kill(pid, 0); return true; } catch { return false; } };

if (process.argv[2] === '--agent') {
  let prompt = '';
  for await (const chunk of process.stdin) prompt += chunk;
  const kind = [['Draft the required behavior', 'draft'], ['Verify that the implemented behavior', 'final'],
    ['Judge why the implementation', 'judge'], ['Fix the implementation', 'fix']]
    .find(([start]) => prompt.includes(start))?.[1];
  if (!kind) { console.log('TITLE: fixture PR\nBODY: fixture body'); process.exit(0); }
  const dir = join(process.argv[3], basename(process.cwd()));
  const file = name => join(dir, name);
  // Two agents of one session must never work at the same time.
  const previous = existsSync(file('pid')) ? Number(readFileSync(file('pid'), 'utf8')) : 0;
  if (previous && alive(previous)) appendFileSync(file('overlap'), `${kind} started during ${previous}\n`);
  writeFileSync(file('pid'), String(process.pid));
  appendFileSync(file('calls'), `${JSON.stringify({ kind, prompt, pid: process.pid })}\n`);
  const count = readFileSync(file('calls'), 'utf8').split('\n').filter(line => line.startsWith(`{"kind":"${kind}"`)).length;
  while (existsSync(file(`block-${kind}`))) await delay(50);
  const answers = existsSync(file(kind)) ? readFileSync(file(kind), 'utf8').trim().split('\n') : [];
  const answer = answers.shift();
  writeFileSync(file(kind), answers.join('\n'));
  if (kind === 'draft') {
    const saved = `Counter saved ${count}`;
    console.log(`\`\`\`quint
module model {
  var count: int
  var diagram: { state: str, via: str }
  action init = all { count' = 0, diagram' = { state: "Empty counter", via: "start" } }
  action step = all { count == 0, count' = 7, diagram' = { state: "${saved}", via: "persist seven" } }
  val invPersisted = diagram.state == "${saved}" implies count == 7
  run saveTest = init.then(step).expect(invPersisted and count == 7)
}
\`\`\``);
  } else if (kind === 'judge') {
    console.log(JSON.stringify({ wrong: answer || 'code', reason: 'the contract requires another saved label' }));
  } else if (kind === 'fix') {
    appendFileSync('fixed.txt', `fix ${count}\n`);
    console.log('Fixed.');
  } else {
    const model = prompt.match(/^Approved model file: (.+)$/m)[1];
    const report = { model: 'model.qnt', ci: 'check-model.sh', blockers: [], checks: [], measurements: [], recordings: [] };
    if (answer === 'incomplete') report.incomplete = 'the checker was not available';
    else {
      writeFileSync('model.qnt', readFileSync(model));
      writeFileSync('check-model.sh', 'quint typecheck model.qnt && quint test model.qnt\n');
      if (answer === 'mismatch') report.blockers.push(`difference number ${count}`);
      const measured = spawnSync('cat', ['observed.txt'], { encoding: 'utf8' });
      report.checks.push({ command: 'cat observed.txt', exit: measured.status, excerpt: measured.stdout.trim(), earlier: false });
    }
    console.log(JSON.stringify(report));
  }
  process.exit(0);
}

const root = await realpath(await mkdtemp(join(tmpdir(), 'cruise-quint-recovery-')));
const reports = resolve(process.env.WEBUI_QUINT_REPORT_DIR ?? 'target/formal-reports/quint-recovery');
const tools = join(root, 'bin');
const agents = join(root, 'agents');
const env = { PATH: `${tools}${delimiter}${process.env.PATH}`, HOME: root, XDG_CONFIG_HOME: join(root, 'config'),
  XDG_DATA_HOME: join(root, 'data'), XDG_STATE_HOME: join(root, 'state'),
  CRUISE_DISABLE_NOTIFICATIONS: '1', CRUISE_DISABLE_HERDR: '1', CRUISE_UI_LANGUAGE: 'en', NO_COLOR: '1',
  GIT_AUTHOR_NAME: 'Fixture', GIT_AUTHOR_EMAIL: 'fixture@example.invalid',
  GIT_COMMITTER_NAME: 'Fixture', GIT_COMMITTER_EMAIL: 'fixture@example.invalid',
  GIT_CONFIG_NOSYSTEM: '1', GIT_CONFIG_GLOBAL: '/dev/null', GIT_ALLOW_PROTOCOL: 'file' };
const data = join(env.XDG_DATA_HOME, 'cruise');
const self = fileURLToPath(import.meta.url);
const bin = process.env.WEBUI_BDD_BIN ?? resolve('target/debug/cruise-runtime');
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const run = (cmd, args, cwd) => {
  const result = spawnSync(cmd, args, { cwd, env, encoding: 'utf8' });
  assert.ifError(result.error);
  assert.equal(result.status, 0, `${cmd} ${args.join(' ')} failed: ${result.stderr}`);
  return result.stdout;
};
async function until(what, check, limit = 40000) {
  for (const start = Date.now(); Date.now() - start < limit;) {
    const found = await check();
    if (found) return found;
    await delay(50);
  }
  assert.fail(`Timed out waiting for ${what}`);
}

let browser, page, server, closed, base, logs = '', sessions = 0;
async function startServer() {
  logs = '';
  server = spawn(bin, ['daemon', 'serve', '--port', '0', '--webui-dir', resolve('webui')],
    { cwd: root, env, stdio: ['ignore', 'pipe', 'pipe'] });
  const started = server;
  closed = new Promise(ok => started.once('close', ok));
  started.stderr.on('data', chunk => { logs += chunk; });
  const login = await waitForWebUiLogin(started, () => logs);
  base = login.base;
  const context = await browser.newContext({ viewport: { width: 1200, height: 1000 }, reducedMotion: 'reduce' });
  page = await context.newPage();
  page.setDefaultTimeout(20000);
  await loginWebUi(page, login.loginUrl);
}
async function stopServer(signal) {
  await page.context().close();
  server.kill(signal);
  await closed;
}

class Session {
  static async create(name, answers) {
    const session = new Session();
    session.name = name;
    session.id = `202612220000000${String(++sessions).padStart(2, '0')}`;
    session.repo = join(root, name);
    session.origin = join(root, `${name}.git`);
    session.dir = join(data, 'sessions', session.id);
    session.agent = join(agents, session.id);
    for (const dir of [session.repo, session.dir, session.agent]) await mkdir(dir, { recursive: true });
    run('git', ['init', '--bare', '-b', 'main', session.origin], root);
    run('git', ['init', '-b', 'main'], session.repo);
    run('git', ['commit', '--allow-empty', '-m', 'fixture'], session.repo);
    run('git', ['remote', 'add', 'origin', session.origin], session.repo);
    run('git', ['push', '-u', 'origin', 'main'], session.repo);
    for (const [kind, list] of Object.entries(answers)) await writeFile(join(session.agent, kind), list.join('\n'));
    await writeFile(join(session.dir, 'state.json'), JSON.stringify({ id: session.id, base_dir: session.repo, phase: 'Planned',
      config: { kind: 'inline_snapshot' }, input: `Persist the counter for ${name}`, title: `Recovery ${name}`,
      execution_id: randomUUID(), flags: { formal_methods: true }, created_at: '2026-12-22T00:00:00Z' }));
    await writeFile(join(session.dir, 'plan.md'), '# Counter\nPersist the synthetic value seven.\n');
    await writeFile(join(session.dir, 'config.yaml'), `create_pr: true\ncommand: ${JSON.stringify([process.execPath, self, '--agent', agents])}\nflags:\n  formal_methods:\n    quint_review: true\nsteps:\n  implement:\n    command: "printf x >> ${join(session.agent, 'main-runs')}; printf '7\\\\n' > observed.txt"\n`);
    return session;
  }
  async state() { return JSON.parse(await readFile(join(this.dir, 'state.json'), 'utf8')); }
  async calls(kind) {
    const text = await readFile(join(this.agent, 'calls'), 'utf8').catch(() => '');
    return text.split('\n').filter(Boolean).map(line => JSON.parse(line)).filter(call => !kind || call.kind === kind);
  }
  async called(kind, count) {
    return until(`${this.name}: ${kind} call ${count}`, async () => (await this.calls(kind))[count - 1]);
  }
  block(kind) { return writeFile(join(this.agent, `block-${kind}`), ''); }
  unblock(kind) { return rm(join(this.agent, `block-${kind}`)); }
  async code() { return readFile(join((await this.state()).worktree_path, 'fixed.txt'), 'utf8').catch(() => ''); }
  async stage(status) {
    return until(`${this.name}: stage ${status}`, async () => {
      const state = await this.state();
      return state.quint_run?.stage?.status === status && state;
    }).catch(async error => { throw new Error(`${error.message}: ${JSON.stringify((await this.state()).quint_run)} ${JSON.stringify((await this.state()).phase)}`); });
  }
  async phase(name) {
    return until(`${this.name}: phase ${name}`, async () => {
      const state = await this.state();
      return (state.phase === name || Object.hasOwn(Object(state.phase), name)) && state;
    }).catch(async error => { throw new Error(`${error.message}: ${JSON.stringify((await this.state()).phase)}\n${await readFile(join(this.dir, 'run.log'), 'utf8')}`); });
  }
  /// Wait for the first mismatch and remember the model approved before it.
  async mismatched() {
    const recovery = await until(`${this.name}: mismatch`, async () => (await this.state()).quint_run.recovery);
    this.approved = recovery.approved.model_sha256;
  }
  async open() {
    await page.goto(`${base}/sessions/${this.id}`);
    await page.waitForFunction(() => !!window.app);
  }
  /// Fails when anything left this machine's stand-ins before the final check passed.
  async unpublished() {
    assert.equal(await readFile(join(this.agent, 'gh.log'), 'utf8').catch(() => ''), '', `${this.name}: no pull request`);
    assert.equal(run('git', ['branch', '--list'], this.origin).trim(), '* main', `${this.name}: nothing pushed`);
    assert.equal((await this.state()).pr_url ?? null, null);
  }
  async click(label) { await page.getByRole('button', { name: label, exact: true }).click(); }
  async approveFirst() {
    await this.open();
    await this.click('Create worktree (new branch)');
    await this.click('Approve Quint model');
  }
  async review(reason, difference) {
    const panel = page.getByRole('region', { name: 'Quint model review' });
    await panel.getByText('Review the changed Quint model.').waitFor();
    const text = await panel.innerText();
    for (const part of [reason, ...difference]) assert(text.includes(part), `${this.name}: review shows ${part}: ${text}`);
    await panel.getByRole('img').evaluate(img => img.decode());
    assert.equal((await this.stage('candidate')).quint_run.recovery.approved.model_sha256, this.approved);
    await this.unpublished();
    return panel;
  }
  /// The paused question offers exactly `buttons`, plus a text answer when `text` is set.
  async paused(title, buttons, text) {
    const dialog = page.getByRole('dialog');
    await dialog.getByText(title).waitFor();
    const offered = (await dialog.getByRole('button').allInnerTexts()).filter(label => label !== 'Submit');
    assert.deepEqual(offered, buttons);
    assert.equal(await dialog.getByText(text ?? 'Fix the code instead').count(), text ? 1 : 0);
    assert.match(await dialog.innerText(), /Nothing is published\. .*difference number/s);
    await this.unpublished();
    await page.screenshot({ path: join(reports, `${this.name}-paused.png`) });
    return dialog;
  }
  async finished({ model, code, mainRuns = 1 }) {
    const state = await this.phase('Completed');
    const { stage } = state.quint_run;
    assert.equal(stage.status, 'verified');
    if (model) assert.equal(stage.preview.model_sha256, model);
    assert.equal(stage.preview.model_sha256, state.quint_run.recovery.approved.model_sha256);
    assert.equal(await readFile(join(this.agent, 'main-runs'), 'utf8'), 'x'.repeat(mainRuns), 'main steps ran once');
    assert.equal(existsSync(join(this.agent, 'overlap')), false, 'agents never overlapped');
    assert.match(await readFile(join(this.agent, 'gh.log'), 'utf8'), /^pr create /m);
    const branch = state.worktree_branch;
    assert.equal(run('git', ['show', `${branch}:fixed.txt`], this.origin), code, 'published code');
    assert.equal(sha(run('git', ['show', `${branch}:model.qnt`], this.origin)), stage.preview.model_sha256);
    console.log(`${this.name}: verified ${stage.preview.model_sha256.slice(0, 12)} and published once`);
    return state;
  }
}
const accept = () => page.once('dialog', dialog => dialog.accept());
const twoPauses = {
  used: ['Paused: fix rounds used up', ['Continue for 3 more rounds', 'Fix the model']],
  rejected: ['Paused: changed model rejected', ['Fix the model again'], 'Fix the code instead: say what to change'],
};

const scenarios = {
  // The default: nobody is asked, a stopped daemon resumes the same fix, and a check that
  // could not finish is only retried.
  async code() {
    const session = await Session.create('code', { final: ['mismatch', 'incomplete', 'ok'] });
    await session.block('fix');
    await session.approveFirst();
    await session.called('fix', 1);
    const saved = (await session.stage('fixing')).quint_run;
    assert.deepEqual([saved.recovery.list, saved.recovery.rounds, saved.recovery.unattended], [1, 1, 1]);
    assert.equal(await page.getByRole('dialog').count(), 0, 'the AI fixes code without asking');
    await session.unpublished();
    await stopServer('SIGTERM');
    await session.unblock('fix');
    await startServer();
    await session.open();
    await page.getByRole('button', { name: /^(Resume|Retry)$/ }).click();
    let state = await session.phase('Failed');
    assert.match(state.phase.Failed, /could not finish.*checker was not available/);
    assert.deepEqual(state.quint_run.recovery, saved.recovery, 'same round and list');
    const fixes = await session.calls('fix');
    assert.equal(fixes.at(-1).prompt, fixes[0].prompt, 'the same fix resumed');
    assert(fixes[0].prompt.includes('difference number 1'));
    await session.unpublished();
    await session.open();
    await session.click('Retry');
    state = await session.finished({ model: saved.recovery.approved.model_sha256, code: 'fix 2\n' });
    assert.equal((await session.calls('judge')).length, 1);
    assert.equal(state.quint_run.recovery.rounds, 1);
  },

  // The AI may only propose a changed model; its approval leads straight to the check.
  async proposal() {
    const session = await Session.create('proposal', { final: ['mismatch', 'mismatch', 'ok'], judge: ['model', 'code'] });
    await session.approveFirst();
    await session.mismatched();
    const panel = await session.review('Reason: The AI judged the approved model wrong: the contract requires another saved label',
      ['- difference number 1', '-  val invPersisted = diagram.state == "Counter saved 1"', '+  val invPersisted = diagram.state == "Counter saved 2"']);
    await page.screenshot({ path: join(reports, 'proposal-review.png') });
    assert.equal((await session.calls('final')).length, 1, 'nothing is checked before approval');
    assert.equal((await session.calls('fix')).length, 0);
    await panel.getByRole('button', { name: 'Approve changed Quint model', exact: true }).click();
    const state = await session.finished({ code: 'fix 1\n' });
    assert.notEqual(state.quint_run.stage.preview.model_sha256, session.approved);
    assert.equal(state.quint_run.recovery.rounds, 1, 'the approval renewed the rounds');
    const [, second] = await session.calls('final');
    assert(second.prompt.includes(state.quint_run.stage.preview.model_sha256));
  },

  // A rejected change keeps the code and the earlier model, and waits across a restart.
  async rejection() {
    const session = await Session.create('rejection', { final: ['mismatch', 'ok'], judge: ['model'] });
    await session.approveFirst();
    await session.mismatched();
    const panel = await session.review('The AI judged', []);
    await panel.getByRole('button', { name: 'Reject the change and keep the code', exact: true }).click();
    await session.paused(...twoPauses.rejected);
    const saved = (await session.stage('paused')).quint_run;
    assert.equal(saved.stage.preview.model_sha256, session.approved);
    await stopServer('SIGKILL');
    const { worktree_path: worktree } = await session.state();
    await rename(worktree, `${worktree}.moved`);
    await startServer();
    await session.open();
    await page.getByRole('button', { name: /^(Resume|Retry)$/ }).click();
    assert.match((await session.phase('Failed')).phase.Failed, /worktree with this session's code is missing/);
    await rename(`${worktree}.moved`, worktree);
    await session.open();
    await session.click('Retry');
    const dialog = await session.paused(...twoPauses.rejected);
    assert.deepEqual((await session.state()).quint_run, saved);
    await dialog.getByRole('textbox').fill('Rename the saved label in the code');
    await dialog.getByRole('button', { name: 'Submit', exact: true }).click();
    const state = await session.finished({ model: session.approved, code: 'fix 1\n' });
    assert.deepEqual([state.quint_run.recovery.rounds, state.quint_run.recovery.unattended], [1, 0]);
    const [fix] = await session.calls('fix');
    assert(fix.prompt.includes('Rename the saved label in the code') && fix.prompt.includes(`${session.approved}.qnt`));
  },

  // Three rounds, then only a person goes on: once from the CLI, once by fixing the model.
  async rounds() {
    const session = await Session.create('rounds', { final: [...Array(7).fill('mismatch'), 'ok'] });
    await session.approveFirst();
    await session.paused(...twoPauses.used);
    let saved = (await session.stage('paused')).quint_run;
    session.approved = saved.recovery.approved.model_sha256;
    assert.deepEqual([saved.recovery.list, saved.recovery.rounds], [4, 3]);
    assert.equal(await session.code(), 'fix 1\nfix 2\nfix 3\n');
    await stopServer('SIGKILL');
    await startServer();
    assert.deepEqual((await session.state()).quint_run, saved, 'the pause survives a restart');
    const cli = spawn('python3', ['-c', pty, bin, 'run', session.id], { cwd: session.repo, env: { ...env, TERM: 'xterm' }, stdio: ['pipe', 'pipe', 'inherit'] });
    let terminal = '';
    cli.stdout.on('data', chunk => { terminal += chunk; });
    await until('CLI choice', () => terminal.includes('Continue for 3 more rounds') && terminal.includes('Fix the model'));
    assert(terminal.includes('Paused: fix rounds used up') && terminal.includes('difference number 4'), terminal);
    await writeFile(join(reports, 'rounds-cli.txt'), terminal);
    cli.stdin.write('\r');
    await until('second pause', async () => (await session.state()).quint_run.recovery.list === 7 && (await session.state()).quint_run.stage.status === 'paused');
    cli.kill('SIGKILL');
    await session.open();
    const dialog = await session.paused(...twoPauses.used);
    await dialog.getByRole('button', { name: 'Fix the model', exact: true }).click();
    const panel = await session.review('Reason: A person asked to fix the model.', ['- difference number 7']);
    saved = (await session.state()).quint_run.recovery;
    assert.deepEqual([saved.rounds, saved.unattended], [3, 0]);
    await panel.getByRole('button', { name: 'Approve changed Quint model', exact: true }).click();
    const state = await session.finished({ code: [1, 2, 3, 4, 5, 6].map(n => `fix ${n}\n`).join('') });
    assert.equal(state.quint_run.recovery.rounds, 0);
  },

  // "Fix the model" stops the AI's fix, and later its check, without losing code.
  async during() {
    const session = await Session.create('during', { final: ['mismatch', 'mismatch', 'mismatch', 'ok'] });
    await session.approveFirst();
    await session.called('fix', 1);
    await session.block('fix');
    const { pid } = await session.called('fix', 2);
    session.approved = (await session.stage('fixing')).quint_run.recovery.approved.model_sha256;
    accept();
    await session.click('Fix the model');
    let panel = await session.review('Reason: A person asked to fix the model.', ['- difference number 2']);
    assert.equal(alive(pid), false, 'the fix stopped before the draft');
    assert.equal(await session.code(), 'fix 1\n');
    assert.equal(await page.getByRole('button', { name: 'Fix the model', exact: true }).count(), 0);
    await session.unblock('fix');
    await session.block('final');
    await panel.getByRole('button', { name: 'Approve changed Quint model', exact: true }).click();
    const check = await session.called('final', 3);
    const second = (await session.state()).quint_run.recovery.approved.model_sha256;
    assert.notEqual(second, session.approved);
    session.approved = second;
    assert.match(run(bin, ['fix-model', session.id], session.repo), /stops its current work and drafts/);
    panel = await session.review('Reason: A person asked to fix the model.', []);
    assert.equal(alive(check.pid), false);
    await session.unblock('final');
    await panel.getByRole('button', { name: 'Approve changed Quint model', exact: true }).click();
    const state = await session.finished({ code: 'fix 1\nfix 3\n' });
    assert.notEqual(state.quint_run.stage.preview.model_sha256, second);
  },

  // Sessions that an older Cruise failed keep their list and code and continue from them.
  async legacy() {
    const session = await Session.create('legacy', { final: ['mismatch', 'ok'] });
    await session.block('judge');
    await session.approveFirst();
    await session.called('judge', 1);
    const other = await Session.create('legacy-model', { final: ['mismatch', 'ok'] });
    await other.block('judge');
    await other.approveFirst();
    await other.called('judge', 1);
    await stopServer('SIGKILL');
    // A killed daemon cannot stop its agents.
    for (const old of [session, other]) {
      process.kill((await old.called('judge', 1)).pid, 'SIGKILL');
      await rm(join(old.agent, 'pid'));
    }
    for (const old of [session, other]) {
      const state = await old.state();
      const { preview } = state.quint_run.stage;
      old.approved = preview.model_sha256;
      state.quint_run = { mode: 'on', stage: { status: 'running', preview, finalizing: true } };
      state.phase = { Failed: 'Final Quint verification blocked: difference number 1' };
      await writeFile(join(old.dir, 'state.json'), JSON.stringify(state));
      const artifacts = join(old.dir, 'artifacts', 'quint', state.execution_id);
      for (const name of await readdir(artifacts)) if (name.startsWith('mismatches-')) await rm(join(artifacts, name));
      await old.unblock('judge');
    }
    await startServer();
    await session.open();
    await session.click('Retry');
    const state = await session.finished({ model: session.approved, code: 'fix 1\n' });
    assert.deepEqual([state.quint_run.recovery.list, state.quint_run.recovery.rounds], [1, 1]);
    assert.equal((await session.calls('final')).length, 2, 'the failed check was not repeated');

    await other.open();
    accept();
    await other.click('Fix the model');
    const panel = await other.review('Reason: A person asked to fix the model.', ['- difference number 1']);
    await panel.getByRole('button', { name: 'Approve changed Quint model', exact: true }).click();
    const run_ = await other.phase('Completed');
    assert.equal((await other.calls('fix')).length, 0);
    assert.notEqual(run_.quint_run.stage.preview.model_sha256, other.approved);
    console.log('legacy-model: a changed model was approved and verified');
  },
};

// Runs a command on a terminal, passing input and output through.
const pty = `import os, pty, select, sys
pid, terminal = pty.fork()
if pid == 0: os.execv(sys.argv[1], sys.argv[1:])
while True:
    ready, _, _ = select.select([0, terminal], [], [])
    try: data = os.read(ready[0], 65536)
    except OSError: break
    if not data: break
    if ready[0] == 0: os.write(terminal, data)
    else: sys.stdout.buffer.write(data); sys.stdout.flush()`;

const chosen = process.argv.length > 2 ? process.argv.slice(2) : Object.keys(scenarios);
const watchdog = setTimeout(() => { console.error('Quint recovery watchdog expired', logs); server?.kill('SIGKILL'); process.exit(1); }, 240000);
try {
  for (const dir of [data, reports, tools, agents, join(env.XDG_CONFIG_HOME, 'cruise')]) await mkdir(dir, { recursive: true });
  await writeFile(join(env.XDG_CONFIG_HOME, 'cruise', 'default.yaml'), 'check_base_ci: false\n');
  await writeFile(join(tools, 'gh'), `#!/bin/sh\n[ "$1" = --version ] && exit 0\nprintf '%s\\n' "$*" >> "${agents}/\${PWD##*/}/gh.log"\ncase "$1 $2" in 'pr create') echo https://github.com/example/recovery/pull/1;; *) exit 1;; esac\n`, { mode: 0o755 });
  await symlink(resolve('tests/formal'), join(data, 'quint-tools'), 'dir');
  const browserEnv = { ...process.env };
  for (const key of ['DYLD_LIBRARY_PATH', 'DYLD_FALLBACK_LIBRARY_PATH', 'LD_LIBRARY_PATH']) delete browserEnv[key];
  browser = await chromium.launch({ headless: true, env: browserEnv });
  await startServer();
  for (const name of chosen) await scenarios[name]();
} catch (error) {
  console.error(error, logs);
  for (const id of await readdir(join(data, 'sessions')).catch(() => [])) {
    for (const name of ['state.json', 'run.log']) {
      console.error(id, name, (await readFile(join(data, 'sessions', id, name), 'utf8').catch(() => 'missing')).slice(-4000));
    }
  }
  await page?.screenshot({ path: join(reports, 'failure.png') }).catch(() => {});
  process.exitCode = 1;
} finally {
  clearTimeout(watchdog);
  try { await browser?.close(); }
  finally {
    if (server) { server.kill('SIGKILL'); await closed; }
    await rm(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
  }
}
