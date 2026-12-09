"use strict";
// The math cases FreeHand 0.1.4 fixed, run without a browser: md.js is pure.
const assert = require("assert");
const fs = require("fs");
const path = require("path");
const vm = require("vm");

const source = fs.readFileSync(path.join(__dirname, "..", "src", "web", "md.js"), "utf8");
const context = {};
vm.createContext(context);
vm.runInContext(source, context, { filename: "md.js" });
const html = (text) => context.markdown(text);

for (const formula of ["$f(x)$", "$O(n)$", "$-x$", "$0$"]) {
  assert.match(html(formula), /<math/, `not math: ${formula}`);
}
assert.match(html(String.raw`$\mathbb{1}$`), /𝟙/, "\mathbb{1} did not become the indicator");
assert.match(html(String.raw`\begin{equation}
x = 1
\end{equation}`), /<math/, "bare equation is not math");
assert.match(html(String.raw`$\left|x\right|$`), /<math/, "\left| did not parse");
const table = html("| a | b |\n|---|---|\n| $|x|$ | y |");
assert.equal((table.match(/<td/g) || []).length, 2, `table math split a cell: ${table}`);
console.log("web math ok");
