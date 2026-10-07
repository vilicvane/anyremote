// A manual Host/browser comparison. Authentication starts only after a click.
// Serve only the existing test fixture on loopback; never enumerate credentials.
import { createServer } from 'node:http';
import { readFile, mkdir, writeFile, access } from 'node:fs/promises';
import { spawn } from 'node:child_process';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { randomUUID } from 'node:crypto';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const complete = process.argv.includes('--complete');
const instruction = complete
  ? '请点“创建测试 Passkey”，选择 1Password 并完成保存，再点“使用测试 Passkey”。成功标准是“签名验证通过”。测试凭据会保存在 1Password 中。'
  : '请点“创建测试 Passkey”，查看系统选择器是否有 1Password，再取消。';
const edge = join(process.env['ProgramFiles(x86)'] || 'C:\\Program Files (x86)', 'Microsoft', 'Edge', 'Application', 'msedge.exe');
await access(edge);
const run = join(root, 'artifacts', 'host-passkey-comparison', randomUUID());
await mkdir(run, { recursive: true });
const html = (await readFile(join(root, 'examples', 'passkey-fixture.html'), 'utf8'))
  .replace('<title>AnyRemote Passkey test</title>', '<title>Host 本机 Edge 对照</title>')
  .replace('<h1>Host Passkey 转发测试</h1>', '<h1>Host 本机 Edge 对照</h1>')
  .replace('通过 Windows 系统认证接口连接 Host，无需浏览器扩展。请在 AnyRemote 客户端中操作此页面。',
    '本页直接在 Host 本机 Edge 中运行，使用独立浏览器配置且禁用扩展。' + instruction);
const server = createServer((req, res) => {
  if (req.method !== 'GET' || req.url !== '/') {
    res.writeHead(404).end();
    return;
  }
  res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-store' });
  res.end(html);
});
await new Promise((ok, fail) => {
  server.once('error', fail);
  server.listen(0, '127.0.0.1', ok);
});
const url = `http://localhost:${server.address().port}/`;
const args = [
  `--user-data-dir=${join(run, 'profile')}`,
  '--no-first-run', '--no-default-browser-check', '--disable-extensions',
  '--disable-background-mode', '--new-window', url,
];
const child = spawn(edge, args, { stdio: 'ignore' });
const close = () => { server.closeAllConnections(); server.close(); };
child.once('error', error => { console.error(error.message); process.exitCode = 1; close(); });
child.once('exit', close);
process.once('SIGINT', close);
process.once('SIGTERM', close);
await writeFile(join(run, 'run.json'), JSON.stringify({
  time: new Date().toISOString(), browserPid: child.pid, url,
  fixture: 'examples/passkey-fixture.html', extensions: false, complete,
}, null, 2));
console.log('Host 本机 Edge 对照已打开。' + instruction);
console.log('关闭这一个 Edge 窗口后，对照服务会自动退出。');
