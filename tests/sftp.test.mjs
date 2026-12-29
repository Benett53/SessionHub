import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { compileFunction } from "node:vm";
import ts from "typescript";
import * as util from "../src/util.ts";

// Exercise the tab's actual handlers with in-memory replacements for Tauri and the DOM.
const source = readFileSync(new URL("../src/sftp.ts", import.meta.url), "utf8");
const init = compileFunction(ts.transpile(source, {
  module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022,
}), ["exports", "require"]);

function browser(names, api, modal) {
  let filter;
  const modules = {
    "./api": { api, sessionTitle: () => "test" },
    "./util": util,
    "./state": { state: { isWindows: () => true } },
    "./tab": { nextTabKey: () => "tab" },
    "./i18n": { t: (s) => s },
    "./icons": { icon: () => null },
    "./ui": {
      h: (_, props) => {
        if (props.class === "sftp-filter") filter = props;
        return props;
      },
      confirmDialog: async () => true,
      modal,
    },
    "@tauri-apps/plugin-dialog": { open: async () => "C:\\dest" },
  };
  const exports = {};
  init(exports, (name) => modules[name] ?? {});
  const tab = new exports.SftpTab({}, {});
  Object.assign(tab, {
    connId: "original", path: "/A", status: "connected",
    entries: names.map((name) => ({ name })), selected: new Set(names),
    renderList: () => {}, load: async () => {},
    transfer: (_, name, run) => run(name, {}),
  });
  return { tab, filter };
}

test("deleting keeps the original directory and stops after reconnect", async () => {
  const calls = [];
  const { tab } = browser(["a", "b", "c"], {
    sftpRemove: async (id, path) => {
      calls.push([id, path]);
      tab.path = "/B";
      if (calls.length === 2) tab.connId = "new";
    },
  });
  await tab.remove();
  assert.deepEqual(calls, [["original", "/A/a"], ["original", "/A/b"]]);
});

test("filtering drops hidden selections even after clearing the filter", async () => {
  const removed = [];
  const { tab, filter } = browser(["one", "two"], {
    sftpRemove: async (_, path) => removed.push(path),
  });
  tab.anchor = "two";
  filter.value = "ON";
  filter.oninput();
  assert.equal(tab.anchor, null);
  filter.value = "";
  filter.oninput();
  await tab.remove();
  assert.deepEqual(removed, ["/A/one"]);
});

for (const choice of ["skip", "rename", "overwrite"]) {
  test("colliding Windows download names: " + choice, async () => {
    const calls = [];
    let prompts = 0;
    const { tab } = browser(["a:b", "a?b"], {
      sftpDownload: async (_, remote, local, mode) => {
        calls.push([remote, local, mode]);
        tab.path = "/B";
        return calls.length === 2 ? null : local;
      },
    }, async (dialog) => {
      prompts++;
      assert.equal(dialog.cancelValue, "skip");
      return choice;
    });
    await tab.download();
    const dest = "C:\\dest\\a_b";
    const expected = [["/A/a:b", dest, "check"], ["/A/a?b", dest, "check"]];
    if (choice !== "skip") expected.push(["/A/a?b", dest, choice]);
    assert.deepEqual(calls, expected);
    assert.equal(prompts, 1);
  });
}
