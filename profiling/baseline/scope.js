import { Counter } from 'k6/metrics';
const c = new Counter('orders');
export const options = { thresholds: { 'orders{region:west}': ['count<1'] } };
export default function () {
  c.add(1, { region: 'west' });
}
