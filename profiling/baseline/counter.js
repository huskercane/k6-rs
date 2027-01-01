import { Counter } from 'k6/metrics';
const c = new Counter('orders');
export const options = { thresholds: { orders: ['count==1'] } };
export default function () {
  c.add(0);
  c.add(0.5);
  c.add(0.5);
}
