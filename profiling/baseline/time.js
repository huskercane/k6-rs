import http from 'k6/http';
export default function () {
  const t = http.get('http://127.0.0.1:18877/').timings;
  console.log(
    'duration minus parts',
    t.duration - t.sending - t.waiting - t.receiving,
    'connecting',
    t.connecting,
  );
}
