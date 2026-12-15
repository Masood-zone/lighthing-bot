#!/usr/bin/env node
/**
 * Builds the Rust shared hunter and copies the binary to backend-rust/bin/,
 * where `pnpm start:all` (and start-app.cmd) pick it up. Run this on a
 * developer machine with Rust installed, then commit the binary so clients
 * get it through git without installing Rust.
 *
 *   pnpm build:hunter
 */
'use strict';

const { spawnSync } = require('child_process');
const path = require('path');
const fs = require('fs');

const IS_WIN = process.platform === 'win32';
const RUST_DIR = path.resolve(__dirname, '..', '..', 'backend-rust');
const EXE = IS_WIN ? 'lightning-bot-api.exe' : 'lightning-bot-api';
const TARGET_DIR = process.env.CARGO_TARGET_DIR
  ? path.resolve(RUST_DIR, process.env.CARGO_TARGET_DIR)
  : path.join(RUST_DIR, 'target');
const BUILT = path.join(TARGET_DIR, 'release', EXE);
const BIN_DIR = path.join(RUST_DIR, 'bin');
const DEST = path.join(BIN_DIR, EXE);

console.log('Building the Rust hunter with "cargo build --release"...');
const result = IS_WIN
  ? spawnSync('cargo build --release', { cwd: RUST_DIR, stdio: 'inherit', shell: true })
  : spawnSync('cargo', ['build', '--release'], { cwd: RUST_DIR, stdio: 'inherit' });

if (result.error || result.status !== 0) {
  console.error(result.error
    ? `Could not run cargo: ${result.error.message}. Install Rust from https://rustup.rs`
    : `cargo build failed with exit code ${result.status}.`);
  process.exit(1);
}
if (!fs.existsSync(BUILT)) {
  console.error(`Build finished but ${BUILT} was not found.`);
  process.exit(1);
}

fs.mkdirSync(BIN_DIR, { recursive: true });
fs.copyFileSync(BUILT, DEST);
if (!IS_WIN) fs.chmodSync(DEST, 0o755);
const mb = (fs.statSync(DEST).size / (1024 * 1024)).toFixed(1);
console.log(`Copied ${EXE} (${mb} MB) to ${path.relative(process.cwd(), DEST) || DEST}`);
console.log('Commit it so clients get the hunter without installing Rust.');
