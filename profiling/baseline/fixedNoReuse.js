import http from 'k6/http';
export const options = {
  noConnectionReuse: true,
  scenarios: {
    run: { executor: 'per-vu-iterations', vus: 16, iterations: 50 },
  },
  thresholds: { http_req_failed: ['rate==0'] },
};
export default function () {
  const r = http.get('http://127.0.0.1:18878/fixed');
  if (r.status !== 200) console.log('status', r.status, r.error, r.error_code);
}
