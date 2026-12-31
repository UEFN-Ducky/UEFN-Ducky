#!/usr/bin/env node
/** Refuse to ship debug ingest / noisy console helpers in the Store EXE. */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.join(path.dirname(fileURLToPath(import.meta.url)), "..");
const src = path.join(root, "src");
const viteConfig = path.join(root, "vite.config.ts");

const BANNED = [
  ["127.0.0.1:7248", "debug ingest host must not be in src/"],
  ["X-Debug-Session-Id", "debug session header must not be in src/"],
  ["#region agent log", "agent-log debug regions must not ship"],
  ["[chat-list]", "chat-list console probe must not ship"],
];

let failed = false;
for (const name of fs.readdirSync(src, { recursive: true })) {
  if (!/\.(tsx?|css|html|json)$/.test(name) || /\.test\./.test(name)) continue;
  const text = fs.readFileSync(path.join(src, name), "utf8");
  for (const [pattern, label] of BANNED) {
    if (!text.includes(pattern)) continue;
    console.error(`Ship gate: ${label}\n${name}`);
    failed = true;
  }
}

const vite = fs.readFileSync(viteConfig, "utf8");
if (!vite.includes('"console.log"') || !vite.includes("pure:")) {
  console.error("Ship gate: vite.config.ts must drop console.log/info/debug in production");
  failed = true;
}

if (failed) process.exit(1);
console.log("Ship gate: no debug ingest, production console drop");
