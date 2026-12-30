#!/usr/bin/env node
'use strict';
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { signedFile } = require('./release.js');
const { name } = require('./package.json');

async function main(args) {
  const windows = process.platform === 'win32';
  if (!windows && !['linux', 'darwin'].includes(process.platform)) {
    throw new Error(`no build for ${process.platform}`);
  }
  const file = windows ? 'install.ps1' : 'install.sh';
  const script = await signedFile('latest/download', file);
  // An installer without options (0.1.54) ignores them and installs, so
  // "--uninstall" would install. Refuse instead.
  if (args.length && !script.includes(windows ? '[switch]$Uninstall' : '--uninstall')) {
    throw new Error('the current installer takes no options; nothing was done.');
  }
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `${name}-`));
  try {
    const saved = path.join(dir, file);
    fs.writeFileSync(saved, script);
    let program = 'sh';
    let before = [saved];
    const env = { ...process.env };
    if (windows) {
      program = path.join(process.env.SystemRoot, 'System32', 'WindowsPowerShell', 'v1.0', 'powershell.exe');
      before = ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', saved];
      // Started from PowerShell 7, its module path would break Windows PowerShell.
      for (const key of Object.keys(env)) if (key.toLowerCase() === 'psmodulepath') delete env[key];
    }
    const result = spawnSync(program, [...before, ...args], { stdio: 'inherit', env });
    if (result.error) throw result.error;
    return result.status ?? 1;
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

main(process.argv.slice(2)).then(
  (code) => {
    process.exitCode = code;
  },
  (error) => {
    console.error(`${name}: ${error.message}`);
    process.exitCode = 1;
  },
);
