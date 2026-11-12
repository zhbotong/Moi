// 原生 UI 守卫：用 TypeScript AST 精确检查 src 下的 .tsx/.ts，发现浏览器原生 UI 即以非 0 退出。
// 检查项：
//   1. 调用 alert / confirm / prompt（含 window.xxx）
//   2. 原生控件标签：<select> <dialog> <datalist> <details> <summary> <progress> <meter>
//   3. 原生输入类型：<input type="date|time|datetime-local|month|week|color|checkbox|radio|file|range|search|number">
//   4. DOM 元素上的原生 title 属性（会弹出浏览器原生提示）；自写组件的 title prop 不受影响
//   5. 其它会弹出原生界面的 API：showPicker / window.open / print()
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';
import ts from 'typescript';

// 项目路径可能含中文，必须用 fileURLToPath 解码，而不是直接取 URL.pathname
const ROOT = fileURLToPath(new URL('../src/', import.meta.url));
const BAD_TAGS = new Set(['select', 'dialog', 'datalist', 'details', 'summary', 'progress', 'meter', 'option', 'optgroup']);
const BAD_INPUT = new Set(['date', 'time', 'datetime-local', 'month', 'week', 'color', 'checkbox', 'radio', 'file', 'range', 'search', 'number']);
const BAD_CALLS = new Set(['alert', 'confirm', 'prompt', 'showPicker', 'print']);

function walk(dir) {
  return readdirSync(dir).flatMap((n) => {
    const p = join(dir, n);
    return statSync(p).isDirectory() ? walk(p) : /\.(tsx?|jsx?)$/.test(n) ? [p] : [];
  });
}

const problems = [];
for (const file of walk(ROOT)) {
  const text = readFileSync(file, 'utf8');
  const sf = ts.createSourceFile(file, text, ts.ScriptTarget.Latest, true, file.endsWith('x') ? ts.ScriptKind.TSX : ts.ScriptKind.TS);
  const report = (node, msg) => {
    const { line } = sf.getLineAndCharacterOfPosition(node.getStart());
    problems.push(`${relative(process.cwd(), file)}:${line + 1}  ${msg}`);
  };
  // 本文件 import / 声明的同名函数（如 ui/confirm.tsx 的 Promise 版 confirm）不是浏览器全局，放行
  const local = new Set();
  const collect = (n) => {
    if (ts.isImportDeclaration(n) && n.importClause) {
      const c = n.importClause;
      if (c.name) local.add(c.name.text);
      if (c.namedBindings && ts.isNamedImports(c.namedBindings)) c.namedBindings.elements.forEach((e) => local.add(e.name.text));
    } else if (ts.isFunctionDeclaration(n) && n.name) local.add(n.name.text);
    else if (ts.isVariableDeclaration(n) && ts.isIdentifier(n.name)) local.add(n.name.text);
    ts.forEachChild(n, collect);
  };
  collect(sf);
  const visit = (node) => {
    if (ts.isJsxOpeningElement(node) || ts.isJsxSelfClosingElement(node)) {
      const tag = node.tagName.getText(sf);
      if (/^[a-z]/.test(tag)) {
        if (BAD_TAGS.has(tag)) report(node, `原生标签 <${tag}>`);
        for (const a of node.attributes.properties) {
          if (!ts.isJsxAttribute(a)) continue;
          const name = a.name.getText(sf);
          if (name === 'title') report(a, `<${tag}> 上的 title 属性会触发浏览器原生提示`);
          if (tag === 'input' && name === 'type' && a.initializer && ts.isStringLiteral(a.initializer) && BAD_INPUT.has(a.initializer.text)) {
            report(a, `<input type="${a.initializer.text}"> 是原生控件`);
          }
        }
      }
    }
    if (ts.isCallExpression(node)) {
      const e = node.expression;
      const name = ts.isIdentifier(e) ? e.text : ts.isPropertyAccessExpression(e) ? e.name.text : '';
      const obj = ts.isPropertyAccessExpression(e) ? e.expression.getText(sf) : '';
      const bareGlobal = obj === '' && !local.has(name);
      if (BAD_CALLS.has(name) && (bareGlobal || obj === 'window' || obj === 'globalThis' || name === 'showPicker')) report(node, `调用 ${obj ? obj + '.' : ''}${name}()`);
      if (name === 'open' && obj === 'window') report(node, '调用 window.open()');
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
}

if (problems.length) {
  console.error(`发现 ${problems.length} 处原生 UI：\n` + problems.join('\n'));
  process.exit(1);
}
console.log('✓ 未发现浏览器原生 UI');
