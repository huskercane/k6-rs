import http from 'k6/http';
export const options = { iterations: 64 };
export default function () {
  http.get('http://127.0.0.1:18878/data', {
    tags: { partition: String(__ITER % 16) },
  });
}
