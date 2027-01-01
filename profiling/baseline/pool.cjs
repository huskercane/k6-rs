// Run with node profiling/baseline/pool.cjs [path/to/k6-rs] [path/to/k6].
// Counts connections and complete requests on an ephemeral loopback server.
const http = require('node:http');
const { mkdtempSync, writeFileSync, unlinkSync, rmdirSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join, resolve } = require('node:path');
const { promisify } = require('node:util');
const execFile = promisify(require('node:child_process').execFile);

async function measure(binary, kind, vus, iterations) {
  let sockets = 0, requests = 0, active = 0, peak = 0;
  const server = http.createServer((req, res) => {
    requests++;
    peak = Math.max(peak, ++active);
    setTimeout(() => { active--; res.end('ok'); }, kind === 'delay' ? 20 : 1);
  });
  server.on('connection', () => sockets++);
  const dir = mkdtempSync(join(tmpdir(), 'k6-pool-'));
  const script = join(dir, 'test.js');
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  const port = server.address().port;
  const names = Array.from({length: 5}, (_, i) => 'host' + i + '.test');
  const hosts = Object.fromEntries(names.map(name => [name, '127.0.0.1']));
  const urls = kind === 'hosts' ? names.map(name => 'http://' + name + ':' + port + '/')
    : Array(6).fill('http://127.0.0.1:' + port + '/');
  const options = { hosts, scenarios: { load: { executor: 'per-vu-iterations', vus, iterations } },
    thresholds: { http_req_failed: ['rate==0'] } };
  try {
    writeFileSync(script, `import http from 'k6/http';
import {sleep} from 'k6';
export const options = ${JSON.stringify(options)};
const urls = ${JSON.stringify(urls)};
export default function () {
  // Stagger startup to avoid overflowing the loopback accept queue.
  if (__ITER === 0 && ${vus} > 1) sleep(__VU * 0.002);
  const start = Date.now();
  ${kind === 'hosts' ? 'for (const url of urls) http.get(url);' : 'http.batch(urls);'}
  ${kind === 'delay' ? "console.log('batch_ms=' + (Date.now() - start));" : ''}
}`);
    const {stdout, stderr} = await execFile(binary.includes("/") ? resolve(binary) : binary, ['run', script], {
      cwd: dir, timeout: 60000, env: { ...process.env, K6_NO_USAGE_REPORT: 'true',
        NO_PROXY: '*', no_proxy: '*', K6RS_HTTP_CLIENT: 'hyper' }
    });
    const times = Array.from((stdout+stderr).matchAll(/batch_ms=(\d+)/g), m => +m[1]).sort((a,b)=>a-b);
    if (kind === 'delay' && times.length !== iterations) throw Error('Missing batch timings');
    const mid = Math.floor(times.length / 2);
    const medianMs = times.length ? (times[mid] + times[(times.length-1) >> 1]) / 2 : undefined;
    console.log(JSON.stringify({binary, kind, vus, iterations, requests, sockets, peak, medianMs}));
    if (requests !== vus * iterations * urls.length) throw Error('Unexpected arrival count');
  } finally {
    server.close();
    try { unlinkSync(script); } catch (error) { if (error.code !== "ENOENT") throw error; }
    rmdirSync(dir);
  }
}
(async () => {
  const binaries = process.argv.slice(2);
  for (const binary of binaries.length ? binaries : [join(process.cwd(),'target/release/k6-rs'), 'k6']) {
    await measure(binary, 'hosts', 1, 20);
    await measure(binary, 'batch', 10, 20);
    await measure(binary, 'batch', 50, 20);
    await measure(binary, 'delay', 1, 10);
  }
})().catch(e => { console.error(e); process.exitCode = 1; });
