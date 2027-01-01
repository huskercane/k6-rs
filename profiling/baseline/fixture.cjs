const http = require('node:http');
let hits = {},
  connections = 0,
  times = [];
const server = http.createServer((req, res) => {
  if (req.url === '/report') {
    res.end(JSON.stringify({ hits, connections, times }));
    hits = {};
    connections = 0;
    times = [];
    return;
  }
  const key = req.method + ' ' + req.url;
  hits[key] = (hits[key] || 0) + 1;
  if (req.url === '/slow') {
    times.push(performance.now());
    return setTimeout(() => res.end('ok'), 20);
  }
  if (req.url === '/redirect') {
    res.writeHead(302, { Location: '/done' });
    res.end();
    return;
  }
  res.end(req.method);
});
server.on('connection', () => connections++);
server.listen(18878, '127.0.0.1', () => console.log('ready'));
