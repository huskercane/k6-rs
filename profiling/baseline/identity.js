import execution from 'k6/execution';
export const options = {
  scenarios: {
    checkout: { executor: 'per-vu-iterations', vus: 3, iterations: 1 },
  },
};
export default function () {
  console.log(
    'identity',
    execution.scenario.name,
    execution.vu.idInTest,
    execution.scenario.iterationInTest,
  );
}
