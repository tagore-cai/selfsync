// Batch-import bookmarks into the isolated test Chrome profile via CDP.
import fs from 'fs';

const WS_URL = process.argv[2];
const bookmarks = JSON.parse(fs.readFileSync('/tmp/bookmarks-to-import.json', 'utf8'));
const BATCH = 40;

async function main() {
  const ws = new WebSocket(WS_URL);
  let id = 0;
  const pending = new Map();
  ws.onmessage = (e) => {
    const m = JSON.parse(e.data);
    if (m.id && pending.has(m.id)) { pending.get(m.id)(m); pending.delete(m.id); }
  };
  await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
  const call = (method, params = {}) => new Promise((r) => {
    const i = ++id; pending.set(i, r);
    ws.send(JSON.stringify({ id: i, method, params }));
  });

  const c = await call('Target.createTarget', { url: 'chrome://bookmarks' });
  await new Promise((r) => setTimeout(r, 2000));
  const a = await call('Target.attachToTarget', { targetId: c.result.targetId, flatten: true });
  const sid = a.result.sessionId;
  const send = (method, params = {}) => new Promise((r) => {
    const i = ++id; pending.set(i, r);
    ws.send(JSON.stringify({ id: i, method, params, sessionId: sid }));
  });
  await send('Runtime.enable');
  await new Promise((r) => setTimeout(r, 1000));

  let created = 0;
  for (let i = 0; i < bookmarks.length; i += BATCH) {
    const slice = bookmarks.slice(i, i + BATCH);
    const payload = JSON.stringify(slice.map(b => ({ title: b.title, url: b.url })));
    const r = await send('Runtime.evaluate', {
      expression: `(async () => {
        const items = ${payload};
        const other = await new Promise(res => chrome.bookmarks.getTree(n => res(n[0].children.find(x => x.id === '2') || n[0].children[1])));
        let ok = 0;
        for (const it of items) {
          try { await new Promise(res => chrome.bookmarks.create({ parentId: other.id, title: it.title, url: it.url }, res)); ok++; } catch(e) {}
        }
        return ok;
      })()`,
      returnByValue: true,
      awaitPromise: true,
    });
    const n = r.result?.result?.value || 0;
    created += n;
    console.log(`batch ${Math.floor(i/BATCH)+1}: +${n} (total ${created})`);
  }
  console.log('DONE created=' + created);
  await call('Target.closeTarget', { targetId: c.result.targetId });
  ws.close();
}
main().catch((e) => { console.error('ERR', e); process.exit(1); });
