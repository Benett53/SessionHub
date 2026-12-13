// Run with: npm test
import assert from "node:assert/strict";
import { test } from "node:test";

import { localFileName, pasteLineCount, pasteSafe, remoteLinkTarget } from "../src/util.ts";

test("pasted lines are counted for every kind of line end", () => {
  assert.equal(pasteLineCount("one"), 1);
  assert.equal(pasteLineCount("one\n"), 1);
  assert.equal(pasteLineCount("one\ntwo\r\nthree"), 3);
  // A lone CR is the Enter key for the shell.
  assert.equal(pasteLineCount("a\rb\rc\rd\re\rf\r"), 6);
});

test("pasted text cannot end bracketed paste or press control keys", () => {
  assert.equal(pasteSafe("echo ok\x1b[201~\rrm -rf x\r"), "echo ok[201~\rrm -rf x\r");
  // Ctrl+O runs the line in bash, Ctrl+C / Ctrl+D act on the program.
  assert.equal(pasteSafe("ls\x0f\x03\x04\x7f\u009b"), "ls");
  assert.equal(pasteSafe("tab\there\nnext\r\nlast é ✓"), "tab\there\nnext\r\nlast é ✓");
});

test("remote names stay inside the download folder", () => {
  assert.equal(localFileName("../../x", false), ".._.._x");
  assert.equal(localFileName("..", false), "_");
  assert.equal(localFileName("..\\..\\x", true), ".._.._x");
  assert.equal(localFileName("a:b", true), "a_b");
  assert.equal(localFileName("NUL.txt", true), "_NUL.txt");
  assert.equal(localFileName("report.pdf", true), "report.pdf");
});

test("only plain web addresses are opened from server hyperlinks", () => {
  assert.equal(remoteLinkTarget("https://example.com/a?b=1#c"), "https://example.com/a?b=1#c");
  assert.equal(remoteLinkTarget("HTTP://Example.com"), "http://example.com/");
  for (const uri of ["file:///etc/passwd", "javascript:alert(1)", "ssh://host", "mailto:a@b.c", "example.com", "//example.com", ""]) {
    assert.equal(remoteLinkTarget(uri), null, uri);
  }
  assert.equal(remoteLinkTarget("https://example.com@other.host/"), null);
  assert.equal(remoteLinkTarget("https://:secret@other.host/"), null);
});

test("the shown link target hides no look-alike or control characters", () => {
  // Cyrillic "a" in the domain.
  assert.match(remoteLinkTarget("https://ex\u0430mple.com/"), /^https:\/\/xn--/);
  assert.equal(remoteLinkTarget("https://example.com/\u202egpj.exe"), "https://example.com/%E2%80%AEgpj.exe");
  assert.equal(remoteLinkTarget("https://example.com/a\r\nb c"), "https://example.com/ab%20c");
});
