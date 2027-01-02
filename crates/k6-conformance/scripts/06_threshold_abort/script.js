import http from 'k6/http';
import { sleep } from 'k6';

// CG-4 conformance script: threshold lifecycle with abortOnFail.
//
// `http_reqs` reaches 5 within half a second. The threshold `count<5` then fails for
// good; with `abortOnFail: true` and `delayAbortEval: '500ms'` the periodic evaluator
// cancels the run. Without it, the run would take the full 10s and only fail at the
// end (still exit 99, but after about 100 requests).
//
// Both binaries should:
//   - exit 99 (threshold failed),
//   - well before the 10s natural end (because of abort),
//   - so the server sees far fewer than the ~100 requests of a full run.
export const options = {
  vus: 1,
  duration: '10s',
  thresholds: {
    'http_reqs': [
      { threshold: 'count<5', abortOnFail: true, delayAbortEval: '500ms' },
    ],
  },
};

const BASE = __ENV.K6_TEST_URL;

export default function () {
  http.get(`${BASE}/get`);
  // Without it the count depends on the speed of the machine.
  sleep(0.1);
}
