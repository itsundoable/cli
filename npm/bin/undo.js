#!/usr/bin/env node
// Runs the native `undo` binary. On first use it downloads the build for this platform from
// the GitHub Release matching this package's version, checks its SHA-256, and caches it.
// No install scripts, so it works with npx, pnpm dlx, bunx and package managers that block them.
'use strict';
const { spawnSync, execFileSync } = require('node:child_process');
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const { version } = require('../package.json');
const targets = {
	'darwin arm64': 'aarch64-apple-darwin',
	'darwin x64': 'x86_64-apple-darwin',
	'linux arm64': 'aarch64-unknown-linux-musl',
	'linux x64': 'x86_64-unknown-linux-musl',
	'win32 x64': 'x86_64-pc-windows-msvc',
	'win32 arm64': 'x86_64-pc-windows-msvc'
};
const target = targets[`${process.platform} ${process.arch}`];
if (!target) {
	console.error(`undo: no build for ${process.platform} ${process.arch} yet. See https://github.com/itsundoable/undo-cli`);
	process.exit(1);
}
const windows = process.platform === 'win32';
const base =
	process.env.UNDOABLE_CACHE_DIR ||
	(windows
		? path.join(process.env.LOCALAPPDATA || os.homedir(), 'undoable')
		: path.join(process.env.XDG_CACHE_HOME || path.join(os.homedir(), '.cache'), 'undoable'));
const dir = path.join(base, version);
const exe = path.join(dir, windows ? 'undo.exe' : 'undo');

async function download(url) {
	const res = await fetch(url, { redirect: 'follow' });
	if (!res.ok) throw new Error(`${url} answered ${res.status}`);
	return Buffer.from(await res.arrayBuffer());
}

async function install() {
	const asset = `undo-${target}.${windows ? 'zip' : 'tar.gz'}`;
	const url = `https://github.com/itsundoable/undo-cli/releases/download/v${version}/${asset}`;
	process.stderr.write(`undo: downloading ${version} for ${target}…\n`);
	const [archive, sum] = await Promise.all([download(url), download(`${url}.sha256`)]);
	const actual = crypto.createHash('sha256').update(archive).digest('hex');
	if (actual !== sum.toString().trim().split(/\s+/)[0]) throw new Error('checksum mismatch, refusing to run the download');
	fs.mkdirSync(dir, { recursive: true });
	const file = path.join(dir, asset);
	fs.writeFileSync(file, archive);
	// tar ships with macOS, Linux and Windows 10 or newer, and reads zip files too.
	execFileSync('tar', ['-xf', file, '-C', dir], { stdio: 'ignore' });
	fs.rmSync(file);
	if (!windows) fs.chmodSync(exe, 0o755);
}

(async () => {
	if (!fs.existsSync(exe)) {
		try {
			await install();
		} catch (e) {
			console.error(`undo: could not install: ${e.message}`);
			process.exit(1);
		}
	}
	const r = spawnSync(exe, process.argv.slice(2), { stdio: 'inherit' });
	if (r.error) {
		console.error(`undo: ${r.error.message}`);
		process.exit(1);
	}
	process.exit(r.status ?? 1);
})();
