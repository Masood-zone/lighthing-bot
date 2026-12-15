#!/usr/bin/env node
/**
 * Starts the Rust shared hunter and the Node backend together.
 *
 *   pnpm start:all
 *
 * 1. Starts the hunter in ../backend-rust (it reads backend-rust/.env):
 *    - the prebuilt backend-rust/bin/lightning-bot-api(.exe) if it exists, so
 *      clients need no Rust toolchain (made by `pnpm build:hunter`);
 *    - otherwise `cargo run --release`, for developers with Rust installed.
 *    HUNTER_FROM_SOURCE=1 forces `cargo run` even when the binary exists.
 * 2. Waits for the hunter at http://127.0.0.1:<PORT>/api/health (1 min for the
 *    binary, up to 15 min for cargo because the first release build is slow).
 * 3. Runs `node src/server.js` in backend/ (reads backend/.env).
 * 4. Prefixes every output line with [rust] or [node].
 * 5. Ctrl+C stops both. If one exits, the other is stopped and the exit code
 *    is reported.
 * 6. If there is no binary and no cargo, or the hunter fails to start, Node
 *    runs alone.
 *
 * Built-in modules only; works on Windows, macOS and Linux.
 */
'use strict';

const { spawn, spawnSync } = require('child_process');
const http = require('http');
const path = require('path');
const fs = require('fs');

const IS_WIN = process.platform === 'win32';
const BACKEND_DIR = path.resolve(__dirname, '..');
const RUST_DIR = path.resolve(BACKEND_DIR, '..', 'backend-rust');
const HUNTER_EXE = IS_WIN ? 'lightning-bot-api.exe' : 'lightning-bot-api';
const HUNTER_BIN = path.join(RUST_DIR, 'bin', HUNTER_EXE);
const BINARY_HEALTH_TIMEOUT_MS = 60 * 1000;
const CARGO_HEALTH_TIMEOUT_MS = 15 * 60 * 1000;
const HEALTH_POLL_MS = 1000;
const KILL_GRACE_MS = 5000;

const COLORS = process.stdout.isTTY && !process.env.NO_COLOR
  ? { rust: '\x1b[33m', node: '\x1b[36m', main: '\x1b[35m', reset: '\x1b[0m' }
  : { rust: '', node: '', main: '', reset: '' };

function tag(name) {
  return `${COLORS[name] || ''}[${name}]${COLORS.reset}`;
}

function log(msg) {
  process.stdout.write(`${tag('main')} ${msg}\n`);
}

function warn(msg) {
  process.stderr.write(`${tag('main')} WARNING: ${msg}\n`);
}

/** Minimal .env reader: KEY=VALUE lines, optional quotes, # comments. */
function readEnvFile(file) {
  const out = {};
  let text;
  try {
    text = fs.readFileSync(file, 'utf8');
  } catch {
    return out;
  }
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim();
    if (!line || line.startsWith('#')) continue;
    const eq = line.indexOf('=');
    if (eq <= 0) continue;
    const key = line.slice(0, eq).replace(/^export\s+/, '').trim();
    let value = line.slice(eq + 1).trim();
    if ((value.startsWith('"') && value.endsWith('"')) || (value.startsWith("'") && value.endsWith("'"))) {
      value = value.slice(1, -1);
    }
    out[key] = value;
  }
  return out;
}

// Port and host the hunter binds to, from backend-rust/.env (defaults match main.rs).
const rustEnvFile = readEnvFile(path.join(RUST_DIR, '.env'));
const HUNTER_PORT = Number(rustEnvFile.PORT || 3101) || 3101;
const rawHost = rustEnvFile.HOST || '127.0.0.1';
const HUNTER_HOST = rawHost === '0.0.0.0' || rawHost === '::' ? '127.0.0.1' : rawHost;

/** Pipes a stream to stdout/stderr, prefixing each complete line. */
function pipeWithPrefix(stream, name, target) {
  let buffer = '';
  stream.setEncoding('utf8');
  stream.on('data', (chunk) => {
    buffer += chunk;
    const lines = buffer.split(/\r?\n/);
    buffer = lines.pop();
    for (const line of lines) target.write(`${tag(name)} ${line}\n`);
  });
  stream.on('end', () => {
    if (buffer) target.write(`${tag(name)} ${buffer}\n`);
    buffer = '';
  });
}

const children = {}; // name -> ChildProcess
let shuttingDown = false;

function startChild(name, command, args, cwd, useShell) {
  // With a shell, Node wants one command string (args are not escaped anyway).
  const child = spawn(useShell ? [command, ...args].join(' ') : command, useShell ? [] : args, {
    cwd,
    env: process.env,
    stdio: ['ignore', 'pipe', 'pipe'],
    shell: useShell,
    // Own process group on Unix so we can stop cargo and the binary it runs.
    detached: !IS_WIN,
    windowsHide: true,
  });
  pipeWithPrefix(child.stdout, name, process.stdout);
  pipeWithPrefix(child.stderr, name, process.stderr);
  children[name] = child;
  return child;
}

function isRunning(child) {
  return child && child.exitCode === null && child.signalCode === null;
}

/** Stops a child and everything it spawned. Resolves once it has exited. */
function stopChild(name) {
  const child = children[name];
  if (!isRunning(child)) return Promise.resolve();
  return new Promise((resolve) => {
    child.once('exit', () => resolve());
    if (IS_WIN) {
      spawnSync('taskkill', ['/pid', String(child.pid), '/T', '/F'], { stdio: 'ignore', windowsHide: true });
    } else {
      try { process.kill(-child.pid, 'SIGTERM'); } catch { try { child.kill('SIGTERM'); } catch {} }
      setTimeout(() => {
        if (isRunning(child)) {
          try { process.kill(-child.pid, 'SIGKILL'); } catch { try { child.kill('SIGKILL'); } catch {} }
        }
      }, KILL_GRACE_MS).unref();
    }
    // Never hang shutdown on a process that refuses to report its exit.
    setTimeout(resolve, KILL_GRACE_MS + 2000).unref();
  });
}

async function shutdown(exitCode, reason) {
  if (shuttingDown) return;
  shuttingDown = true;
  if (reason) log(reason);
  await Promise.all(Object.keys(children).map(stopChild));
  log('All services stopped.');
  process.exit(exitCode);
}

function checkHealth() {
  return new Promise((resolve) => {
    const req = http.get(
      { host: HUNTER_HOST, port: HUNTER_PORT, path: '/api/health', timeout: 2000 },
      (res) => {
        res.resume();
        resolve(res.statusCode >= 200 && res.statusCode < 300);
      },
    );
    req.on('timeout', () => req.destroy());
    req.on('error', () => resolve(false));
  });
}

function hasCargo() {
  const result = IS_WIN
    ? spawnSync('cargo --version', { shell: true, encoding: 'utf8', windowsHide: true })
    : spawnSync('cargo', ['--version'], { encoding: 'utf8' });
  if (result.status === 0) return (result.stdout || '').trim();
  return null;
}

/** Newest modification time of any file under dir (0 if unreadable). */
function newestMtime(dir) {
  let newest = 0;
  let entries;
  try {
    entries = fs.readdirSync(dir, { withFileTypes: true });
  } catch {
    return 0;
  }
  for (const entry of entries) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) newest = Math.max(newest, newestMtime(full));
    else {
      try { newest = Math.max(newest, fs.statSync(full).mtimeMs); } catch {}
    }
  }
  return newest;
}

/** Decides how to run the hunter: prebuilt binary, cargo, or not at all. */
function chooseHunterLaunch() {
  const fromSource = process.env.HUNTER_FROM_SOURCE === '1';
  const hasBinary = fs.existsSync(HUNTER_BIN);
  const cargoVersion = (fromSource || !hasBinary) ? hasCargo() : null;

  if (hasBinary && !fromSource) {
    // On a developer machine, point out a binary older than the source.
    if (newestMtime(path.join(RUST_DIR, 'src')) > fs.statSync(HUNTER_BIN).mtimeMs && hasCargo()) {
      warn(`${path.join('backend-rust', 'bin', HUNTER_EXE)} is older than backend-rust/src. ` +
        'Run "pnpm build:hunter" to rebuild it, or set HUNTER_FROM_SOURCE=1 to use cargo.');
    }
    return {
      command: HUNTER_BIN, args: [], shell: false, timeoutMs: BINARY_HEALTH_TIMEOUT_MS,
      description: `prebuilt ${path.join('backend-rust', 'bin', HUNTER_EXE)}`,
    };
  }
  if (!cargoVersion) {
    warn(fromSource
      ? 'HUNTER_FROM_SOURCE=1 is set but cargo was not found on PATH.'
      : `No prebuilt hunter at ${path.join('backend-rust', 'bin', HUNTER_EXE)} and cargo was not found on PATH.`);
    return null;
  }
  if (!fs.existsSync(path.join(RUST_DIR, 'Cargo.toml'))) {
    warn(`Rust hunter source not found at ${RUST_DIR}.`);
    return null;
  }
  return {
    command: 'cargo', args: ['run', '--release'], shell: IS_WIN, timeoutMs: CARGO_HEALTH_TIMEOUT_MS,
    description: `"cargo run --release" (${cargoVersion}); the first build can take several minutes`,
  };
}

/** Starts the hunter. Resolves true once healthy, false if it failed. */
async function startRust() {
  if (!fs.existsSync(RUST_DIR)) {
    warn(`Rust hunter folder not found at ${RUST_DIR}.`);
    return false;
  }
  const launch = chooseHunterLaunch();
  if (!launch) return false;
  if (!fs.existsSync(path.join(RUST_DIR, '.env'))) {
    warn('backend-rust/.env is missing; copy backend-rust/.env.example and set HUNTER_SHARED_SECRET.');
  }

  if (await checkHealth()) {
    warn(`Something is already answering on http://${HUNTER_HOST}:${HUNTER_PORT}/api/health. ` +
      'Stop it first, or the new hunter cannot bind its port.');
  }

  log(`Starting Rust hunter: ${launch.description}...`);
  const rust = startChild('rust', launch.command, launch.args, RUST_DIR, launch.shell);

  let exited = false;
  let spawnError = null;
  rust.once('exit', () => { exited = true; });
  rust.once('error', (err) => { spawnError = err; exited = true; });

  const deadline = Date.now() + launch.timeoutMs;
  let lastNotice = Date.now();
  while (Date.now() < deadline) {
    if (shuttingDown) return false;
    if (exited) {
      const detail = spawnError ? spawnError.message : `exit code ${rust.exitCode ?? rust.signalCode}`;
      warn(`Rust hunter failed to build or start (${detail}).`);
      return false;
    }
    if (await checkHealth()) {
      log(`Rust hunter is up at http://${HUNTER_HOST}:${HUNTER_PORT}.`);
      return true;
    }
    if (Date.now() - lastNotice >= 30000) {
      lastNotice = Date.now();
      log(`Still waiting for the Rust hunter (${Math.round((deadline - Date.now()) / 1000)}s left)...`);
    }
    await new Promise((r) => setTimeout(r, HEALTH_POLL_MS));
  }
  warn(`Rust hunter did not answer /api/health within ${Math.round(launch.timeoutMs / 1000)} seconds.`);
  await stopChild('rust');
  return false;
}

function startNode() {
  log('Starting Node backend with "node src/server.js"...');
  return startChild('node', process.execPath, ['src/server.js'], BACKEND_DIR, false);
}

function watchExit(name, otherName) {
  const child = children[name];
  child.once('exit', (code, signal) => {
    if (shuttingDown) return;
    const how = signal ? `signal ${signal}` : `exit code ${code}`;
    const other = otherName && isRunning(children[otherName]) ? `; stopping ${otherName}` : '';
    const label = name === 'rust' ? 'Rust hunter' : 'Node backend';
    shutdown(code ?? 1, `${label} exited (${how})${other}.`);
  });
  child.once('error', (err) => {
    if (shuttingDown) return;
    shutdown(1, `${name} failed to start: ${err.message}`);
  });
}

async function main() {
  for (const sig of ['SIGINT', 'SIGTERM', 'SIGHUP', 'SIGBREAK']) {
    try {
      process.on(sig, () => shutdown(0, `Received ${sig}; stopping all services...`));
    } catch {
      // Signal not supported on this platform.
    }
  }

  const rustOk = await startRust();
  if (shuttingDown) return;

  if (!rustOk) {
    warn('Shared hunter disabled: running the Node backend on its own. Users will hunt individually.');
    delete children.rust;
  }

  startNode();
  if (rustOk) {
    watchExit('rust', 'node');
    watchExit('node', 'rust');
  } else {
    watchExit('node', null);
  }
}

main().catch((err) => {
  warn(err && err.stack ? err.stack : String(err));
  shutdown(1);
});
