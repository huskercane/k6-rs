import http from 'k6/http';

// A fixed amount of work, so that both engines send the same requests and the
// measured quantity is the time they need.
export const options = {
  scenarios: {
    get: { executor: 'shared-iterations', vus: 200, iterations: 50000, maxDuration: '5m' },
  },
};

export default function () {
  http.get(`${__ENV.K6_TEST_URL}/get`);
}
