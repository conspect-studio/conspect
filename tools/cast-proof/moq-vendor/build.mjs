// npm ci && npm run build  ->  ../../../crates/multiview-control/src/cast_receiver/moq-vendor.js
import { build } from 'esbuild';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
const here = path.dirname(fileURLToPath(import.meta.url));
const out = path.resolve(here, '..', '..', '..', 'crates', 'multiview-control', 'src', 'cast_receiver', 'moq-vendor.js');
await build({ entryPoints: [path.join(here, 'entry.js')], bundle: true, format: 'iife', globalName: 'MoqVendor', minify: true,
  target: 'chrome87', legalComments: 'none', outfile: out, banner: { js: '/* @moq/net 0.4.7 + @moq/hang 0.5.4 (MIT OR Apache-2.0), built by tools/cast-proof/moq-vendor. Do not edit. */' } });
console.log(`${out} ${fs.statSync(out).size} bytes`);
