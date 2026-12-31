// Run the same standalone server as the appliance and the website image.
// Next omits the static assets from its trace and changes cwd on startup.
import { cpSync, existsSync } from 'node:fs';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';

const { values } = parseArgs({
  options: {
    port: { type: 'string', short: 'p' },
    hostname: { type: 'string', short: 'H' },
  },
});
const port = values.port ?? process.env.PORT ?? '3000';
if (!/^\d+$/.test(port) || Number(port) < 1 || Number(port) > 65535) {
  throw new Error('Expected a port between 1 and 65535');
}
process.env.PORT = port;
process.env.HOSTNAME = values.hostname ?? process.env.HOSTNAME ?? '0.0.0.0';
if (process.env.npm_package_name === 'nos-panel') {
  process.env.PANEL_DATA = resolve(process.env.PANEL_DATA || 'data');
  if (process.env.PANEL_SEED) process.env.PANEL_SEED = resolve(process.env.PANEL_SEED);
}

const root = resolve('.next/standalone');
cpSync('.next/static', resolve(root, '.next/static'), { recursive: true });
if (existsSync('public')) cpSync('public', resolve(root, 'public'), { recursive: true });
await import(pathToFileURL(resolve(root, 'server.js')).href);
