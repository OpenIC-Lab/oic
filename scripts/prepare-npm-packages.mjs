#!/usr/bin/env node
/**
 * Generate the npm distribution tree for @openic/oic and its 8 platform binary
 * optionalDependency sub-packages from release build artifacts.
 *
 * Usage:
 *   node scripts/prepare-npm-packages.mjs \
 *     --version 0.1.16 \
 *     --artifacts ./artifacts \
 *     --out ./npm-dist \
 *     [--scope @openic] \
 *     [--repo OpenIC-Lab/oic] \
 *     [--check-cargo] \
 *     [--allow-missing]
 */

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, "..");

export const TARGETS = [
  {
    artifact: "oic-linux-x86_64-gnu",
    suffix: "oic-linux-x64-gnu",
    binName: "oic",
    os: ["linux"],
    cpu: ["x64"],
    libc: ["glibc"],
    label: "Linux x64 (glibc >= 2.17)",
  },
  {
    artifact: "oic-linux-aarch64-gnu",
    suffix: "oic-linux-arm64-gnu",
    binName: "oic",
    os: ["linux"],
    cpu: ["arm64"],
    libc: ["glibc"],
    label: "Linux arm64 (glibc >= 2.17)",
  },
  {
    artifact: "oic-linux-x86_64-musl",
    suffix: "oic-linux-x64-musl",
    binName: "oic",
    os: ["linux"],
    cpu: ["x64"],
    libc: ["musl"],
    label: "Linux x64 (static musl)",
  },
  {
    artifact: "oic-linux-aarch64-musl",
    suffix: "oic-linux-arm64-musl",
    binName: "oic",
    os: ["linux"],
    cpu: ["arm64"],
    libc: ["musl"],
    label: "Linux arm64 (static musl)",
  },
  {
    artifact: "oic-darwin-x86_64",
    suffix: "oic-darwin-x64",
    binName: "oic",
    os: ["darwin"],
    cpu: ["x64"],
    label: "macOS x64",
  },
  {
    artifact: "oic-darwin-aarch64",
    suffix: "oic-darwin-arm64",
    binName: "oic",
    os: ["darwin"],
    cpu: ["arm64"],
    label: "macOS arm64 (Apple Silicon)",
  },
  {
    artifact: "oic-windows-x86_64.exe",
    suffix: "oic-win32-x64",
    binName: "oic.exe",
    os: ["win32"],
    cpu: ["x64"],
    label: "Windows x64",
  },
  {
    artifact: "oic-windows-aarch64.exe",
    suffix: "oic-win32-arm64",
    binName: "oic.exe",
    os: ["win32"],
    cpu: ["arm64"],
    label: "Windows arm64",
  },
];

const SEMVER_RE = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/;

function parseArgs(argv) {
  const opts = {
    version: "",
    artifacts: "",
    out: "",
    scope: "@openic",
    repo: process.env.GITHUB_REPOSITORY || "OpenIC-Lab/oic",
    checkCargo: false,
    allowMissing: false,
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    switch (arg) {
      case "--version":
        opts.version = argv[++i] || "";
        break;
      case "--artifacts":
        opts.artifacts = argv[++i] || "";
        break;
      case "--out":
        opts.out = argv[++i] || "";
        break;
      case "--scope":
        opts.scope = argv[++i] ?? "";
        break;
      case "--repo":
        opts.repo = argv[++i] || opts.repo;
        break;
      case "--check-cargo":
        opts.checkCargo = true;
        break;
      case "--allow-missing":
        opts.allowMissing = true;
        break;
      default:
        throw new Error(`Unknown argument: ${arg}`);
    }
  }

  return opts;
}

export function readCargoVersion(cargoTomlPath = path.join(REPO_ROOT, "Cargo.toml")) {
  const raw = fs.readFileSync(cargoTomlPath, "utf8");
  const match = raw.match(/^version\s*=\s*"([^"]+)"/m);
  if (!match) {
    throw new Error(`Could not find package version in ${cargoTomlPath}`);
  }
  return match[1].trim();
}

function formatPkgName(scope, suffix) {
  return scope ? `${scope}/${suffix}` : suffix;
}

export function prepareNpmPackages({
  version,
  artifactsDir,
  outDir,
  scope = "@openic",
  repo = "OpenIC-Lab/oic",
  checkCargo = false,
  allowMissing = false,
  repoRoot = REPO_ROOT,
}) {
  const cleanVersion = String(version || "").trim().replace(/^v/, "");
  if (!SEMVER_RE.test(cleanVersion)) {
    throw new Error(`Invalid semver version: "${version}"`);
  }

  const cleanScope = String(scope || "").trim().replace(/\/$/, "");
  if (cleanScope && !cleanScope.startsWith("@")) {
    throw new Error(`npm scope must start with '@' (got "${scope}")`);
  }

  const cleanRepo = String(repo || "OpenIC-Lab/oic").trim().replace(/^\/|\/$/g, "");
  if (!/^[^/]+\/[^/]+$/.test(cleanRepo)) {
    throw new Error(`Invalid GitHub repo slug: "${repo}"`);
  }

  if (checkCargo) {
    const cargoVersion = readCargoVersion(path.join(repoRoot, "Cargo.toml"));
    const tagCore = cleanVersion.split(/[-+]/)[0];
    const cargoCore = cargoVersion.split(/[-+]/)[0];
    if (cleanVersion !== cargoVersion && tagCore !== cargoCore) {
      throw new Error(
        `Release version (${cleanVersion}) does not match Cargo.toml version (${cargoVersion})`
      );
    }
  }

  if (!artifactsDir) {
    throw new Error("--artifacts directory is required");
  }
  if (!outDir) {
    throw new Error("--out directory is required");
  }

  const absArtifacts = path.resolve(artifactsDir);
  const absOut = path.resolve(outDir);
  const packagesRoot = path.join(absOut, "packages");

  fs.rmSync(absOut, { recursive: true, force: true });
  fs.mkdirSync(packagesRoot, { recursive: true });

  const commonMeta = {
    version: cleanVersion,
    license: "MIT",
    homepage: "https://openic.tech",
    repository: {
      type: "git",
      url: `git+https://github.com/${cleanRepo}.git`,
    },
    bugs: {
      url: `https://github.com/${cleanRepo}/issues`,
    },
    publishConfig: {
      access: "public",
    },
  };

  const mainPkgName = formatPkgName(cleanScope, "oic");
  const optionalDependencies = {};
  const publishOrder = [];
  const sha256Lines = [];

  for (const target of TARGETS) {
    const srcBinary = path.join(absArtifacts, target.artifact);
    if (!fs.existsSync(srcBinary)) {
      if (allowMissing) {
        continue;
      }
      throw new Error(`Missing release binary: ${srcBinary}`);
    }
    const stat = fs.statSync(srcBinary);
    if (!stat.isFile() || stat.size === 0) {
      throw new Error(`Invalid or empty release binary: ${srcBinary}`);
    }

    const binHash = crypto
      .createHash("sha256")
      .update(fs.readFileSync(srcBinary))
      .digest("hex");
    sha256Lines.push(`${binHash}  ${target.artifact}`);

    const pkgName = formatPkgName(cleanScope, target.suffix);
    const pkgDir = path.join(packagesRoot, target.suffix);
    const binDir = path.join(pkgDir, "bin");
    fs.mkdirSync(binDir, { recursive: true });

    const destBinary = path.join(binDir, target.binName);
    fs.copyFileSync(srcBinary, destBinary);
    if (!target.binName.endsWith(".exe")) {
      fs.chmodSync(destBinary, 0o755);
    }

    const pkgJson = {
      name: pkgName,
      ...commonMeta,
      description: `Prebuilt native binary for ${mainPkgName} (${target.label})`,
      os: target.os,
      cpu: target.cpu,
      ...(target.libc ? { libc: target.libc } : {}),
      files: ["bin", "README.md"],
      preferUnplugged: true,
    };

    fs.writeFileSync(
      path.join(pkgDir, "package.json"),
      `${JSON.stringify(pkgJson, null, 2)}\n`,
      "utf8"
    );
    fs.writeFileSync(
      path.join(pkgDir, "README.md"),
      `# ${pkgName}\n\n` +
        `Platform-specific native binary (${target.label}) for [\`${mainPkgName}\`](https://www.npmjs.com/package/${mainPkgName}).\n\n` +
        `Do not install this package directly; install \`${mainPkgName}\` instead:\n\n` +
        "```bash\n" +
        `npm i -g ${mainPkgName}\n` +
        "```\n",
      "utf8"
    );

    optionalDependencies[pkgName] = cleanVersion;
    publishOrder.push({
      name: pkgName,
      dir: path.relative(absOut, pkgDir),
      isMain: false,
      artifact: target.artifact,
      sizeBytes: stat.size,
    });
  }

  if (publishOrder.length === 0) {
    throw new Error(`No release binaries found in ${absArtifacts}`);
  }

  // Build main wrapper package (@openic/oic)
  const mainDir = path.join(packagesRoot, "oic");
  const mainBinDir = path.join(mainDir, "bin");
  fs.mkdirSync(mainBinDir, { recursive: true });

  const launcherSrc = path.join(repoRoot, "npm", "bin", "oic.js");
  let launcherCode = fs.readFileSync(launcherSrc, "utf8").replace(/\r\n/g, "\n");
  if (cleanScope !== "@openic") {
    launcherCode = launcherCode.replace(
      'const DEFAULT_SCOPE = "@openic";',
      `const DEFAULT_SCOPE = ${JSON.stringify(cleanScope)};`
    );
  }
  const launcherDest = path.join(mainBinDir, "oic.js");
  fs.writeFileSync(launcherDest, launcherCode, "utf8");
  fs.chmodSync(launcherDest, 0o755);

  const readmeSrc = path.join(repoRoot, "README.md");
  if (fs.existsSync(readmeSrc)) {
    fs.copyFileSync(readmeSrc, path.join(mainDir, "README.md"));
  }

  // Bundle SHA256SUMS + zero-npm CDN install scripts inside @openic/oic so
  // cdn.jsdelivr.net/npm/@openic/oic@<ver>/{SHA256SUMS,scripts/install.sh,scripts/install.ps1}
  // are always available without touching GitHub.
  fs.writeFileSync(
    path.join(mainDir, "SHA256SUMS"),
    `${sha256Lines.join("\n")}\n`,
    "utf8"
  );

  const mainScriptsDir = path.join(mainDir, "scripts");
  fs.mkdirSync(mainScriptsDir, { recursive: true });
  for (const scriptName of ["install.sh", "install.ps1"]) {
    const srcScript = path.join(repoRoot, "scripts", scriptName);
    if (fs.existsSync(srcScript)) {
      const content = fs.readFileSync(srcScript, "utf8");
      const destScript = path.join(mainScriptsDir, scriptName);
      fs.writeFileSync(
        destScript,
        scriptName.endsWith(".sh") ? content.replace(/\r\n/g, "\n") : content,
        "utf8"
      );
      if (scriptName.endsWith(".sh")) {
        fs.chmodSync(destScript, 0o755);
      }
    }
  }

  const mainPkgJson = {
    name: mainPkgName,
    ...commonMeta,
    description:
      "OpenIC-Lab CLI (oic) — Unix-style Agent hook & desensitized IC report workflow tool",
    keywords: [
      "openic",
      "oic",
      "ic",
      "eda",
      "chip",
      "analog",
      "rtl",
      "agent",
      "mcp",
      "cli",
    ],
    bin: {
      oic: "bin/oic.js",
    },
    files: ["bin", "scripts", "SHA256SUMS", "README.md"],
    engines: {
      node: ">=18",
    },
    preferUnplugged: true,
    optionalDependencies,
  };

  fs.writeFileSync(
    path.join(mainDir, "package.json"),
    `${JSON.stringify(mainPkgJson, null, 2)}\n`,
    "utf8"
  );

  publishOrder.push({
    name: mainPkgName,
    dir: path.relative(absOut, mainDir),
    isMain: true,
  });

  const manifest = {
    version: cleanVersion,
    scope: cleanScope,
    repo: cleanRepo,
    mainPackage: mainPkgName,
    packages: publishOrder,
  };

  const manifestPath = path.join(absOut, "publish-order.json");
  fs.writeFileSync(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`, "utf8");

  return { manifest, manifestPath, outDir: absOut };
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
  try {
    const opts = parseArgs(process.argv.slice(2));
    const { manifest, manifestPath } = prepareNpmPackages({
      version: opts.version,
      artifactsDir: opts.artifacts,
      outDir: opts.out,
      scope: opts.scope,
      repo: opts.repo,
      checkCargo: opts.checkCargo,
      allowMissing: opts.allowMissing,
    });
    console.log(
      `Prepared ${manifest.packages.length} npm package(s) for ${manifest.mainPackage}@${manifest.version} -> ${manifestPath}`
    );
  } catch (err) {
    console.error(`prepare-npm-packages error: ${err.message}`);
    process.exit(1);
  }
}
