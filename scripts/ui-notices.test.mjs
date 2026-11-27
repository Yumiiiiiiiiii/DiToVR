import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { test } from "node:test";

const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8")
  .replaceAll("\r\n", "\n");

test("UI notices cover the locked Windows renderer dependencies", () => {
  const notices = read("THIRD_PARTY_UI_NOTICES.txt");
  const mit = notices.slice(notices.indexOf("The MIT License (cosmic-text"));
  assert.match(mit, /harfrust 0\.3\.2\nCopyright \(c\) HarfBuzz developers\nCopyright \(c\) 2020 Yevhenii Reizner/);
  assert.match(mit, /fontdb 0\.23\.0\nCopyright \(c\) 2020 Yevhenii Reizner/);
  assert.match(mit, /Permission is hereby granted/);

  for (const manifest of ["Cargo.toml", "desktop/Cargo.toml"]) {
    const tree = spawnSync("cargo", [
      "tree", "--locked", "--manifest-path", manifest, "--target", "x86_64-pc-windows-msvc",
      "-p", "cosmic-text@0.15.0", "-e", "normal,no-proc-macro", "--prefix", "none",
      "--format", "{p} {l}",
    ], { encoding: "utf8", cwd: new URL("../", import.meta.url) });
    assert.equal(tree.status, 0, tree.error?.message ?? tree.stderr);
    for (const line of new Set(tree.stdout.trim().split(/\r?\n/))) {
      const match = /^([\w-]+) v(\d+\.\d+\.\d+) (.+)/.exec(line);
      assert.ok(match, line);
      const [, name, version, licenses] = match;
      const license = name === "libm" ? "libm" : licenses.includes("MIT") ? "MIT"
        : licenses.includes("Apache-2.0") ? "Apache" : "Zlib";
      const start = notices.indexOf({
        MIT: "The MIT License (cosmic-text",
        Apache: "Apache License 2.0 (gpui",
        Zlib: "Zlib License",
        libm: "libm license notices",
      }[license]);
      assert.ok(start >= 0, license);
      const section = notices.slice(start).split(/\n={64}\n(?=\S)/)[0];
      const listing = new RegExp(`(?:^|, )${name} ${version.replaceAll(".", "\\.")}(?:$|, )`, "m");
      assert.match(section, listing, `${manifest} requires ${name} ${version} (${license})`);
    }
  }
});
