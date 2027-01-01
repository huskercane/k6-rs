import http from 'k6/http';
export const options = {
  scenarios: {
    run: {
      executor: 'constant-arrival-rate',
      rate: 500,
      timeUnit: '1s',
      duration: '5s',
      preAllocatedVUs: 32,
      maxVUs: 32,
    },
  },
  thresholds: { http_req_failed: ['rate==0'] },
};
export default function () {
  http.get('http://127.0.0.1:18878/slow');
}
