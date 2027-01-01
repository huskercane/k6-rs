import http from 'k6/http';
export const options = {
  noConnectionReuse: true,
  scenarios: {
    first: { executor: 'per-vu-iterations', vus: 1, iterations: 1 },
    second: {
      executor: 'per-vu-iterations',
      vus: 1,
      iterations: 1,
      startTime: '300ms',
    },
  },
  thresholds: { http_req_failed: ['rate==0'] },
};
export default function () {
  const r = http.get('http://127.0.0.1:18878/fixture');
  console.log('received', r.status, r.error);
}
