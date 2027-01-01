import execution from 'k6/execution';
export const options = { iterations: 3 };
export default function () {
  execution.test.abort('stop now');
}
