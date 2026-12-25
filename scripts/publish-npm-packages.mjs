#!/usr/bin/env node
/**
 * Publish generated @openic/oic platform sub-packages first, then the main
 * @openic/oic wrapper package, with idempotent skip on already-published versions
 * and optional npmmirror.com upstream sync trigger.
 *
 * Usage:
 *   node scripts/publish-npm-packages.mjs \
 *     --manifest ./npm-dist/publish-order.json \
 *     [--tag latest|next] \
 *     [--registry https://registry.npmjs.org] \
 *     [--provenance] \
 *     [--dry-run] \
 *     [--sync-mirror]
 */

import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const NPM_BIN = process.platform === "win32" ? "npm.cmd" : "npm";

function parseArgs(argv) {
  const opts = {
    manifest: "",
    tag: "",
    registry: "https://registry.npmjs.org",
    provenance: false,
    dryRun: false,
    syncMirror: false,
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    switch (arg) {
      case "--manifest":
        opts.manifest = argv[++i] || "";
        break;
      case "--tag":
        opts.tag = argv[++i] || "";
        break;
      case "--registry":
        opts.registry = argv[++i] || opts.registry;
        break;
      case "--provenance":
        opts.provenance = true;
        break;
      case "--dry-run":
        opts.dryRun = true;
        break;
      case "--sync-mirror":
        opts.syncMirror = true;
        break;
      default:
        throw new Error(`Unknown argument: ${arg}`);
    }
  }

  return opts;
}

function isAlreadyPublished(pkgName, version, registry) {
  const res = spawnSync(
    NPM_BIN,
    ["view", `${pkgName}@${version}`, "version", "--registry", registry],
    { encoding: "utf8" }
  );
  if (res.error) {
    throw res.error;
  }
  return res.status === 0 && (res.stdout || "").trim() === version;
}

async function triggerNpmMirrorSync(pkgName) {
  const url = `https://registry-direct.npmmirror.com/-/package/${pkgName}/syncs`;
  try {
    const resp = await fetch(url, {
      method: "PUT",
      signal: AbortSignal.timeout(15000),
    });
    console.log(`[npmmirror] PUT ${pkgName} -> HTTP ${resp.status}`);
  } catch (err) {
    console.warn(`[npmmirror] Sync trigger failed for ${pkgName} (non-fatal): ${err.message}`);
  }
}

export async function publishFromManifest({
  manifestPath,
  tag = "",
  registry = "https://registry.npmjs.org",
  provenance = false,
  dryRun = false,
  syncMirror = false,
}) {
  if (!manifestPath) {
    throw new Error("--manifest path is required");
  }

  const absManifest = path.resolve(manifestPath);
  const baseDir = path.dirname(absManifest);
  const manifest = JSON.parse(fs.readFileSync(absManifest, "utf8"));

  if (!manifest.version || !Array.isArray(manifest.packages) || manifest.packages.length === 0) {
    throw new Error(`Invalid manifest: ${absManifest}`);
  }

  const effTag = tag || (manifest.version.includes("-") ? "next" : "latest");
  const cleanRegistry = registry.replace(/\/$/, "");

  // Ensure sub-packages are always published strictly before the main wrapper package.
  const ordered = [
    ...manifest.packages.filter((p) => !p.isMain),
    ...manifest.packages.filter((p) => p.isMain),
  ];

  const published = [];
  const skipped = [];

  for (const pkg of ordered) {
    const pkgDir = path.resolve(baseDir, pkg.dir);
    if (!fs.existsSync(path.join(pkgDir, "package.json"))) {
      throw new Error(`Missing package.json in ${pkgDir}`);
    }

    if (!dryRun && isAlreadyPublished(pkg.name, manifest.version, cleanRegistry)) {
      console.log(`[npm] Skip ${pkg.name}@${manifest.version} (already published)`);
      skipped.push(pkg.name);
      continue;
    }

    const args = [
      "publish",
      "--access",
      "public",
      "--tag",
      effTag,
      "--registry",
      cleanRegistry,
    ];
    if (provenance && !dryRun) {
      args.push("--provenance");
    }
    if (dryRun) {
      args.push("--dry-run");
    }

    console.log(
      `[npm] ${dryRun ? "Dry-run" : "Publishing"} ${pkg.name}@${manifest.version} (tag=${effTag})...`
    );
    const res = spawnSync(NPM_BIN, args, {
      cwd: pkgDir,
      stdio: "inherit",
    });
    if (res.error) {
      throw res.error;
    }
    if (res.status !== 0) {
      throw new Error(
        `npm publish failed for ${pkg.name}@${manifest.version} (exit=${res.status})`
      );
    }
    published.push(pkg.name);
  }

  if (syncMirror && !dryRun) {
    console.log(`[npmmirror] Triggering upstream sync for ${ordered.length} package(s)...`);
    for (const pkg of ordered) {
      await triggerNpmMirrorSync(pkg.name);
    }
  }

  return { version: manifest.version, tag: effTag, published, skipped };
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
  (async () => {
    try {
      const opts = parseArgs(process.argv.slice(2));
      const result = await publishFromManifest({
        manifestPath: opts.manifest,
        tag: opts.tag,
        registry: opts.registry,
        provenance: opts.provenance,
        dryRun: opts.dryRun,
        syncMirror: opts.syncMirror,
      });
      console.log(
        `[npm] Done: published=${result.published.length}, skipped=${result.skipped.length} (v${result.version}, tag=${result.tag})`
      );
    } catch (err) {
      console.error(`publish-npm-packages error: ${err.message}`);
      process.exit(1);
    }
  })();
}
