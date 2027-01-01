import { sleep } from 'k6';
export const options = {
  scenarios: {
    users: {
      executor: 'per-vu-iterations',
      vus: 512,
      iterations: 10,
      maxDuration: '30s',
    },
  },
};
export default function () {
  sleep(0.1);
}
