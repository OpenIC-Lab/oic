import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  TARGETS,
  prepareNpmPackages,
  readCargoVersion,
} from "./prepare-npm-packages.mjs";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, "..");
const require = createRequire(import.meta.url);
const launcher = require(path.join(REPO_ROOT, "npm", "bin", "oic.js"));

test("getCandidatePackages maps all 6 OS/arch + glibc/musl combinations", () => {
  assert.deepEqual(
    launcher.getCandidatePackages({ platform: "linux", arch: "x64", musl: false }),
    {
      relBin: "bin/oic",
      packages: ["@openic/oic-linux-x64-gnu", "@openic/oic-linux-x64-musl"],
    }
  );
  assert.deepEqual(
    launcher.getCandidatePackages({ platform: "linux", arch: "x64", musl: true }),
    {
      relBin: "bin/oic",
      packages: ["@openic/oic-linux-x64-musl"],
    }
  );
  assert.deepEqual(
    launcher.getCandidatePackages({ platform: "linux", arch: "arm64", musl: false }),
    {
      relBin: "bin/oic",
      packages: ["@openic/oic-linux-arm64-gnu", "@openic/oic-linux-arm64-musl"],
    }
  );
  assert.deepEqual(
    launcher.getCandidatePackages({ platform: "linux", arch: "arm64", musl: true }),
    {
      relBin: "bin/oic",
      packages: ["@openic/oic-linux-arm64-musl"],
    }
  );
  assert.deepEqual(
    launcher.getCandidatePackages({ platform: "darwin", arch: "arm64" }),
    {
      relBin: "bin/oic",
      packages: ["@openic/oic-darwin-arm64", "@openic/oic-darwin-x64"],
    }
  );
  assert.deepEqual(
    launcher.getCandidatePackages({ platform: "darwin", arch: "x64" }),
    {
      relBin: "bin/oic",
      packages: ["@openic/oic-darwin-x64"],
    }
  );
  assert.deepEqual(
    launcher.getCandidatePackages({ platform: "win32", arch: "x64" }),
    {
      relBin: "bin/oic.exe",
      packages: ["@openic/oic-win32-x64"],
    }
  );
  assert.deepEqual(
    launcher.getCandidatePackages({ platform: "win32", arch: "arm64" }),
    {
      relBin: "bin/oic.exe",
      packages: ["@openic/oic-win32-arm64", "@openic/oic-win32-x64"],
    }
  );
});

test("isLinuxMusl distinguishes glibc report header vs musl sharedObjects vs ldd", () => {
  assert.equal(
    launcher.isLinuxMusl({
      getReport: () => ({ header: { glibcVersionRuntime: "2.35" } }),
    }),
    false
  );
  assert.equal(
    launcher.isLinuxMusl({
      getReport: () => ({
        header: { sharedObjects: ["/lib/ld-musl-x86_64.so.1"] },
      }),
    }),
    true
  );
  assert.equal(
    launcher.isLinuxMusl({
      getReport: () => ({ header: {} }),
      spawnSync: () => ({ stdout: "", stderr: "musl libc (x86_64)\nVersion 1.2.4" }),
      existsSync: () => false,
    }),
    true
  );
  assert.equal(
    launcher.isLinuxMusl({
      getReport: () => ({ header: {} }),
      spawnSync: () => ({ stdout: "ldd (Ubuntu GLIBC 2.39) 2.39", stderr: "" }),
      existsSync: () => false,
    }),
    false
  );
});

test("prepareNpmPackages generates 8 sub-packages before main @openic/oic and executes launcher cleanly", () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "oic-npm-test-"));
  try {
    const artifactsDir = path.join(tmpDir, "artifacts");
    const outDir = path.join(tmpDir, "npm-dist");
    fs.mkdirSync(artifactsDir, { recursive: true });

    const cargoVer = readCargoVersion();
    const mockScript = [
      "#!/usr/bin/env sh",
      'if [ "$1" = "--version" ]; then',
      `  echo "oic ${cargoVer}"`,
      "  exit 0",
      "fi",
      'if [ "$1" = "--env-check" ]; then',
      '  echo "${OIC_INSTALL_METHOD}|${OIC_NPM_PACKAGE}"',
      "  exit 0",
      "fi",
      'if [ "$1" = "--exit-code" ]; then',
      '  exit "$2"',
      "fi",
      "exit 0",
      "",
    ].join("\n");

    for (const target of TARGETS) {
      fs.writeFileSync(path.join(artifactsDir, target.artifact), mockScript, "utf8");
    }

    const { manifest } = prepareNpmPackages({
      version: `v${cargoVer}`,
      artifactsDir,
      outDir,
      scope: "@openic",
      repo: "OpenIC-Lab/oic",
      checkCargo: true,
    });

    assert.equal(manifest.version, cargoVer);
    assert.equal(manifest.packages.length, 9);
    assert.equal(manifest.packages[8].name, "@openic/oic");
    assert.equal(manifest.packages[8].isMain, true);
    assert.ok(manifest.packages.slice(0, 8).every((p) => !p.isMain));

    const mainPkg = JSON.parse(
      fs.readFileSync(path.join(outDir, "packages", "oic", "package.json"), "utf8")
    );
    assert.equal(mainPkg.name, "@openic/oic");
    assert.equal(mainPkg.version, cargoVer);
    assert.equal(mainPkg.bin.oic, "bin/oic.js");
    assert.equal(mainPkg.repository.url, "git+https://github.com/OpenIC-Lab/oic.git");
    assert.equal(Object.keys(mainPkg.optionalDependencies).length, 8);
    assert.equal(mainPkg.optionalDependencies["@openic/oic-linux-x64-gnu"], cargoVer);
    assert.equal(mainPkg.optionalDependencies["@openic/oic-linux-x64-musl"], cargoVer);
    assert.equal(mainPkg.optionalDependencies["@openic/oic-darwin-arm64"], cargoVer);
    assert.equal(mainPkg.optionalDependencies["@openic/oic-win32-x64"], cargoVer);
    assert.ok(mainPkg.files.includes("SHA256SUMS"));
    assert.ok(mainPkg.files.includes("scripts"));

    const bundledSums = fs.readFileSync(
      path.join(outDir, "packages", "oic", "SHA256SUMS"),
      "utf8"
    );
    assert.equal(bundledSums.trim().split("\n").length, 8);
    assert.ok(bundledSums.includes("oic-linux-x86_64-gnu"));
    assert.ok(bundledSums.includes("oic-windows-aarch64.exe"));
    assert.ok(
      fs.existsSync(path.join(outDir, "packages", "oic", "scripts", "install.sh"))
    );
    assert.ok(
      fs.existsSync(path.join(outDir, "packages", "oic", "scripts", "install.ps1"))
    );

    const linuxGnuPkg = JSON.parse(
      fs.readFileSync(
        path.join(outDir, "packages", "oic-linux-x64-gnu", "package.json"),
        "utf8"
      )
    );
    assert.deepEqual(linuxGnuPkg.os, ["linux"]);
    assert.deepEqual(linuxGnuPkg.cpu, ["x64"]);
    assert.deepEqual(linuxGnuPkg.libc, ["glibc"]);

    const linuxMuslPkg = JSON.parse(
      fs.readFileSync(
        path.join(outDir, "packages", "oic-linux-x64-musl", "package.json"),
        "utf8"
      )
    );
    assert.deepEqual(linuxMuslPkg.libc, ["musl"]);

    const darwinPkg = JSON.parse(
      fs.readFileSync(
        path.join(outDir, "packages", "oic-darwin-arm64", "package.json"),
        "utf8"
      )
    );
    assert.deepEqual(darwinPkg.os, ["darwin"]);
    assert.deepEqual(darwinPkg.cpu, ["arm64"]);
    assert.equal("libc" in darwinPkg, false);

    // End-to-end launcher execution test on Unix hosts
    if (process.platform !== "win32") {
      const hostSuffix =
        process.platform === "darwin"
          ? `oic-darwin-${process.arch}`
          : `oic-linux-${process.arch}-${launcher.isLinuxMusl() ? "musl" : "gnu"}`;

      const installRoot = path.join(tmpDir, "install", "node_modules", "@openic");
      fs.mkdirSync(installRoot, { recursive: true });
      fs.cpSync(path.join(outDir, "packages", "oic"), path.join(installRoot, "oic"), {
        recursive: true,
      });
      fs.cpSync(
        path.join(outDir, "packages", hostSuffix),
        path.join(installRoot, hostSuffix),
        { recursive: true }
      );

      const launcherPath = path.join(installRoot, "oic", "bin", "oic.js");

      const verRes = spawnSync(process.execPath, [launcherPath, "--version"], {
        encoding: "utf8",
      });
      assert.equal(verRes.status, 0);
      assert.equal(verRes.stdout.trim(), `oic ${cargoVer}`);
      assert.equal(verRes.stderr, "");

      const envRes = spawnSync(process.execPath, [launcherPath, "--env-check"], {
        encoding: "utf8",
      });
      assert.equal(envRes.status, 0);
      assert.equal(envRes.stdout.trim(), "npm|@openic/oic");

      const exitRes = spawnSync(process.execPath, [launcherPath, "--exit-code", "4"], {
        encoding: "utf8",
      });
      assert.equal(exitRes.status, 4);
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("prepareNpmPackages fails when Cargo.toml version mismatches under --check-cargo", () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "oic-npm-mismatch-"));
  try {
    assert.throws(
      () =>
        prepareNpmPackages({
          version: "9.9.9",
          artifactsDir: tmpDir,
          outDir: path.join(tmpDir, "out"),
          checkCargo: true,
        }),
      /does not match Cargo\.toml version/
    );
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
