import http from 'k6/http';
export const options = { iterations: 3, noVUConnectionReuse: true };
export default function () {
  http.request('PROPFIND', 'http://127.0.0.1:18878/method');
  http.get('http://127.0.0.1:18878/redirect');
}
