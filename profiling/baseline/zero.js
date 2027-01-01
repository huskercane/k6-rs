import { Counter } from 'k6/metrics';
const c = new Counter('orders');
export const options = { thresholds: { orders: ['count==0'] } };
export default function () {
  c.add(0);
}
