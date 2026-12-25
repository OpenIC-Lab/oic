#!/usr/bin/env node
"use strict";

const { spawn, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const DEFAULT_SCOPE = "@openic";

function isLinuxMusl(options = {}) {
  const reportFn =
    options.getReport ||
    (typeof process.report?.getReport === "function"
      ? () => process.report.getReport()
      : null);
  const spawnSyncImpl = options.spawnSync || spawnSync;
  const existsSyncImpl = options.existsSync || fs.existsSync;

  if (reportFn) {
    try {
      const report = reportFn();
      const header = report && report.header;
      if (header) {
        if (header.glibcVersionRuntime) {
          return false;
        }
        if (
          Array.isArray(header.sharedObjects) &&
          header.sharedObjects.some((so) => /libc\.musl-|ld-musl-/i.test(String(so)))
        ) {
          return true;
        }
      }
    } catch {
      // Fall through to ldd / filesystem probes.
    }
  }

  try {
    const res = spawnSyncImpl("ldd", ["--version"], { encoding: "utf8" });
    const out = `${res.stdout || ""}${res.stderr || ""}`.toLowerCase();
    if (out.includes("musl")) {
      return true;
    }
    if (out.includes("glibc") || out.includes("gnu libc")) {
      return false;
    }
  } catch {
    // Fall through to Alpine release probe.
  }

  try {
    if (existsSyncImpl("/etc/alpine-release")) {
      return true;
    }
  } catch {
    // Ignore filesystem errors.
  }

  return false;
}

function formatPackageName(scope, suffix) {
  return scope ? `${scope}/${suffix}` : suffix;
}

function getCandidatePackages({
  platform = process.platform,
  arch = process.arch,
  musl,
  scope = DEFAULT_SCOPE,
} = {}) {
  if (platform === "darwin") {
    if (arch === "arm64") {
      return {
        relBin: "bin/oic",
        packages: [
          formatPackageName(scope, "oic-darwin-arm64"),
          formatPackageName(scope, "oic-darwin-x64"),
        ],
      };
    }
    if (arch === "x64") {
      return {
        relBin: "bin/oic",
        packages: [formatPackageName(scope, "oic-darwin-x64")],
      };
    }
    return { relBin: null, packages: [] };
  }

  if (platform === "linux") {
    const useMusl = typeof musl === "boolean" ? musl : isLinuxMusl();
    if (arch === "x64" || arch === "arm64") {
      const gnuPkg = formatPackageName(scope, `oic-linux-${arch}-gnu`);
      const muslPkg = formatPackageName(scope, `oic-linux-${arch}-musl`);
      return {
        relBin: "bin/oic",
        // A static musl binary can also run on glibc hosts as a fallback if gnu wasn't installed;
        // the reverse is not true on musl hosts.
        packages: useMusl ? [muslPkg] : [gnuPkg, muslPkg],
      };
    }
    return { relBin: null, packages: [] };
  }

  if (platform === "win32") {
    if (arch === "x64") {
      return {
        relBin: "bin/oic.exe",
        packages: [formatPackageName(scope, "oic-win32-x64")],
      };
    }
    if (arch === "arm64") {
      return {
        relBin: "bin/oic.exe",
        packages: [
          formatPackageName(scope, "oic-win32-arm64"),
          formatPackageName(scope, "oic-win32-x64"),
        ],
      };
    }
    return { relBin: null, packages: [] };
  }

  return { relBin: null, packages: [] };
}

function resolveBinaryPath(options = {}) {
  const env = options.env || process.env;
  const platform = options.platform || process.platform;
  const arch = options.arch || process.arch;
  const scope = options.scope !== undefined ? options.scope : DEFAULT_SCOPE;
  const requireResolve = options.requireResolve || require.resolve;
  const existsSyncImpl = options.existsSync || fs.existsSync;

  const override = (env.OIC_BINARY_PATH || "").trim();
  if (override) {
    if (!existsSyncImpl(override)) {
      throw new Error(`OIC_BINARY_PATH does not exist: ${override}`);
    }
    return { binPath: override, packageName: null };
  }

  const { relBin, packages } = getCandidatePackages({
    platform,
    arch,
    musl: options.musl,
    scope,
  });

  if (!relBin || packages.length === 0) {
    throw new Error(
      `Unsupported platform for ${formatPackageName(scope, "oic")}: ${platform}/${arch}. ` +
        `Download a binary or build from source at https://github.com/OpenIC-Lab/oic/releases/latest`
    );
  }

  for (const pkgName of packages) {
    try {
      const pkgJsonPath = requireResolve(`${pkgName}/package.json`);
      const binPath = path.join(path.dirname(pkgJsonPath), relBin);
      if (existsSyncImpl(binPath)) {
        return { binPath, packageName: pkgName };
      }
    } catch {
      // Try next candidate package.
    }
  }

  const mainPkg = formatPackageName(scope, "oic");
  throw new Error(
    `Could not locate native oic binary for ${platform}/${arch} (tried: ${packages.join(", ")}).\n` +
      `If you installed with --omit=optional or --no-optional, reinstall without those flags:\n` +
      `  npm i -g ${mainPkg}\n` +
      `China mirror:\n` +
      `  npm i -g ${mainPkg} --registry=https://registry.npmmirror.com`
  );
}

function main() {
  let resolved;
  try {
    resolved = resolveBinaryPath();
  } catch (err) {
    process.stderr.write(`[oic] ${err.message}\n`);
    process.exit(1);
  }

  const mainPkg = formatPackageName(DEFAULT_SCOPE, "oic");
  const env = {
    ...process.env,
    OIC_INSTALL_METHOD: process.env.OIC_INSTALL_METHOD || "npm",
    OIC_NPM_PACKAGE: process.env.OIC_NPM_PACKAGE || mainPkg,
  };

  const child = spawn(resolved.binPath, process.argv.slice(2), {
    stdio: "inherit",
    env,
  });

  const signals =
    process.platform === "win32"
      ? ["SIGINT", "SIGTERM"]
      : ["SIGINT", "SIGTERM", "SIGHUP"];
  const handlers = new Map();

  for (const sig of signals) {
    const handler = () => {
      if (!child.killed) {
        try {
          child.kill(sig);
        } catch {
          // Child already exited.
        }
      }
    };
    handlers.set(sig, handler);
    process.on(sig, handler);
  }

  child.on("error", (err) => {
    for (const [sig, handler] of handlers) {
      process.off(sig, handler);
    }
    process.stderr.write(
      `[oic] Failed to execute ${resolved.binPath}: ${err.message}\n`
    );
    process.exit(1);
  });

  child.on("exit", (code, signal) => {
    for (const [sig, handler] of handlers) {
      process.off(sig, handler);
    }
    if (signal) {
      try {
        process.kill(process.pid, signal);
      } catch {
        process.exit(1);
      }
      return;
    }
    process.exit(code === null ? 1 : code);
  });
}

if (require.main === module) {
  main();
} else {
  module.exports = {
    DEFAULT_SCOPE,
    isLinuxMusl,
    getCandidatePackages,
    resolveBinaryPath,
  };
}
