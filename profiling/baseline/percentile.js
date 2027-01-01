import { Trend } from 'k6/metrics';
const t = new Trend('spikes', true);
export const options = { thresholds: { spikes: ['p(95)<1'] } };
export default function () {
  for (let i = 0; i < 99; i++) t.add(0);
  t.add(100);
}
