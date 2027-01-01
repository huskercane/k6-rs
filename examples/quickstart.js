import { check, sleep } from 'k6';

export const options = { vus: 2, iterations: 6 };

export default function () {
  const cart = JSON.parse('{"items":[12,8],"total":20}');
  check(cart, {
    'cart total matches': (c) => c.items[0] + c.items[1] === c.total,
  });
  sleep(0.1);
}
