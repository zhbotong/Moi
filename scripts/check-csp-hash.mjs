// 检查 deploy/Caddyfile 的 CSP 里写死的内联脚本哈希，和 dist/index.html 里真正的内联脚本是否一致。
// 为什么：线上的 Content-Security-Policy 只放行 'self' 和一个内联脚本（主题初始化）的 sha256。改了 index.html 里的那段脚本、
// 哈希没同步，线上浏览器会直接拦掉它（页面闪白 / 主题不对），而本地开发完全看不出来。
// 用法：先 `pnpm build`，再 `pnpm check:csp`（`pnpm build` 会自动跑）。不一致就退出 1，并打印该写进 Caddyfile 的新值。
import { createHash } from 'node:crypto';
import { existsSync, readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const htmlPath = join(root, 'dist', 'index.html');
const caddyPath = join(root, 'deploy', 'Caddyfile');

if (!existsSync(htmlPath)) {
  console.error('没有 dist/index.html：先 pnpm build');
  process.exit(1);
}
const html = readFileSync(htmlPath, 'utf8');
const caddy = readFileSync(caddyPath, 'utf8');

// 没有 src 属性的 <script>…</script> 就是内联脚本，哈希按里面的原始文本算
const inline = [...html.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/gi)].filter((m) => !/\bsrc\s*=/.test(m[1])).map((m) => m[2]);
const actual = inline.map((s) => `sha256-${createHash('sha256').update(s, 'utf8').digest('base64')}`);

const csp = caddy.split('\n').find((l) => l.includes('Content-Security-Policy')) ?? '';
const allowed = [...csp.matchAll(/'(sha256-[A-Za-z0-9+/=]+)'/g)].map((m) => m[1]);
const scriptSrc = /script-src([^;]*)/.exec(csp)?.[1] ?? '';

if (!csp) {
  console.error('deploy/Caddyfile 里没有找到 Content-Security-Policy');
  process.exit(1);
}
const missing = actual.filter((h) => !allowed.includes(h));
const stale = allowed.filter((h) => !actual.includes(h));
if (/'unsafe-inline'/.test(scriptSrc)) {
  console.error("CSP 的 script-src 里有 'unsafe-inline'：内联脚本的哈希就没有意义了");
  process.exit(1);
}
if (missing.length || stale.length) {
  console.error('✗ CSP 里的内联脚本哈希和 dist/index.html 对不上：');
  for (const h of missing) console.error(`  缺少（页面里有、CSP 里没有）：'${h}'`);
  for (const h of stale) console.error(`  多余（CSP 里有、页面里已经没有）：'${h}'`);
  console.error('改 deploy/Caddyfile 的 script-src，部署时把它拷到服务器 /etc/moi/Caddyfile 并重启 moi-caddy（admin 是关的，reload 不行）。');
  process.exit(1);
}
console.log(`✓ CSP 的内联脚本哈希和 dist/index.html 一致（${actual.length} 段内联脚本）`);
