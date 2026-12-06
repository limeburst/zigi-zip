{% raw %}
// Uploads in pieces (src/server/chunked.rs), shared by the front page and
// the note editor. A piece that fails is sent again from where the server
// says it got to, so a dropped connection costs one piece, not the file.
//
//   zigiUpload(file, {
//     fields,       // sent with the start: note, expires, password
//     signal,       // an AbortSignal: cancels, and drops what was sent
//     onProgress,   // (sentBytes, fileSize)
//     onRetry,      // (seconds) before trying again, or (0) when offline
//     onSaving,     // () once every byte has arrived
//   }) -> Promise of the server's answer: { code, url, name, size }
//
// Rejects with an Error whose message says why; `cancelled` is set on it
// when the signal cancelled it.
window.zigiUpload = (function () {
  const PIECE = 8 * 1024 * 1024;
  // Tries in a row without getting any further, before giving up.
  const TRIES = 8;

  class UploadError extends Error {
    constructor(message, { retry = false, cancelled = false } = {}) {
      super(message);
      this.retry = retry;
      this.cancelled = cancelled;
    }
  }

  const sleep = (ms, signal) => new Promise((resolve, reject) => {
    const t = setTimeout(done, ms);
    function done() { signal && signal.removeEventListener('abort', stop); resolve(); }
    function stop() { clearTimeout(t); reject(new UploadError('upload cancelled', { cancelled: true })); }
    if (signal) signal.addEventListener('abort', stop, { once: true });
  });

  const online = (signal) => navigator.onLine ? Promise.resolve() : new Promise((resolve, reject) => {
    function up() { signal && signal.removeEventListener('abort', stop); resolve(); }
    function stop() { window.removeEventListener('online', up); reject(new UploadError('upload cancelled', { cancelled: true })); }
    window.addEventListener('online', up, { once: true });
    if (signal) signal.addEventListener('abort', stop, { once: true });
  });

  // A request by XHR (fetch can't say how much of a body has gone out).
  // Resolves with { status, data }; rejects, retry set, when no answer came.
  function request(method, url, body, { signal, onSent, type } = {}) {
    return new Promise((resolve, reject) => {
      if (signal && signal.aborted) {
        reject(new UploadError('upload cancelled', { cancelled: true }));
        return;
      }
      const xhr = new XMLHttpRequest();
      const stop = () => xhr.abort();
      if (signal) signal.addEventListener('abort', stop, { once: true });
      const done = () => signal && signal.removeEventListener('abort', stop);
      if (onSent) xhr.upload.addEventListener('progress', (e) => onSent(e.loaded));
      xhr.addEventListener('load', () => {
        done();
        let data = {};
        try { data = JSON.parse(xhr.responseText); } catch (e) {}
        resolve({ status: xhr.status, data });
      });
      xhr.addEventListener('error', () => { done(); reject(new UploadError('connection lost', { retry: true })); });
      xhr.addEventListener('timeout', () => { done(); reject(new UploadError('timed out', { retry: true })); });
      xhr.addEventListener('abort', () => { done(); reject(new UploadError('upload cancelled', { cancelled: true })); });
      xhr.open(method, url);
      if (type) xhr.setRequestHeader('Content-Type', type);
      xhr.send(body);
    });
  }

  const failure = (res) => new UploadError(res.data.error || ('error ' + res.status), {
    // The server, or something before it, is having a moment.
    retry: res.status >= 500 || res.status === 408 || res.status === 429,
  });

  return async function zigiUpload(file, opts = {}) {
    const { fields = {}, signal, onProgress = () => {}, onRetry = () => {}, onSaving = () => {} } = opts;
    const start = await request('POST', '/uploads', JSON.stringify({
      name: file.name, size: file.size, type: file.type, ...fields,
    }), { signal, type: 'application/json' });
    if (start.status !== 200) throw failure(start);
    const id = start.data.id;
    const base = '/uploads/' + encodeURIComponent(id);
    let at = 0;
    let tries = 0;
    // After a failure that may be passing: wait (or for the connection to
    // come back), then ask how much of what was sent did arrive.
    async function recover(e) {
      if (!e.retry || ++tries > TRIES) throw e;
      const wait = Math.min(30, 2 ** (tries - 1));
      if (!navigator.onLine) { onRetry(0); await online(signal); } else { onRetry(wait); await sleep(wait * 1000, signal); }
      try {
        const s = await request('GET', base, null, { signal });
        if (s.status === 200) at = s.data.received;
        else if (s.status === 404) throw failure(s);
      } catch (e2) {
        if (!e2.retry) throw e2;
      }
      onProgress(at, file.size);
    }
    try {
      onProgress(0, file.size);
      for (;;) {
        while (at < file.size) {
          const piece = file.slice(at, Math.min(at + PIECE, file.size));
          try {
            const res = await request('PUT', base + '?offset=' + at, piece, {
              signal, type: 'application/octet-stream',
              onSent: (n) => onProgress(Math.min(at + n, file.size), file.size),
            });
            if (res.status === 200) {
              at = res.data.received;
              tries = 0;
              continue;
            }
            // Out of step (a piece sent twice, or one still being taken in):
            // carry on from where the server says it is.
            if (res.status === 409 && typeof res.data.received === 'number') {
              if (res.data.received === at) await sleep(1000, signal);
              at = res.data.received;
              continue;
            }
            throw failure(res);
          } catch (e) {
            await recover(e);
          }
        }
        onSaving();
        // Finishing again is safe: a finished upload answers with its link.
        try {
          const res = await request('POST', base + '/finish', null, { signal });
          if (res.status === 200) return res.data;
          if (res.status === 409) {
            // Some of it never arrived (the server went down mid-save, say):
            // send it again. Or it is being finished already: ask again soon.
            if (typeof res.data.received === 'number') at = res.data.received;
            else await sleep(2000, signal);
            continue;
          }
          throw failure(res);
        } catch (e) {
          await recover(e);
        }
      }
    } catch (e) {
      // Given up on: let the server drop what it has now, not in a day.
      fetch(base, { method: 'DELETE', keepalive: true }).catch(() => {});
      throw e;
    }
  };
})();

// The files in a paste event, if any. A screenshot pasted from the clipboard
// comes as "image.png", every time: it gets a name saying when instead.
window.zigiPastedFiles = function (e) {
  const data = e.clipboardData;
  if (!data) return [];
  let files = Array.from(data.files || []);
  if (!files.length) {
    files = Array.from(data.items || [])
      .filter((it) => it.kind === 'file')
      .map((it) => it.getAsFile())
      .filter(Boolean);
  }
  const pad = (n) => String(n).padStart(2, '0');
  const d = new Date();
  const stamp = d.getFullYear() + '-' + pad(d.getMonth() + 1) + '-' + pad(d.getDate())
    + ' ' + pad(d.getHours()) + '.' + pad(d.getMinutes()) + '.' + pad(d.getSeconds());
  return files.map((f, i) => {
    if (!/^image\.\w+$/.test(f.name) && f.name) return f;
    const ext = (f.name.match(/\.\w+$/) || ['.' + ((f.type.split('/')[1] || 'bin').split('+')[0])])[0];
    const name = 'pasted ' + stamp + (files.length > 1 ? ' ' + (i + 1) : '') + ext;
    return new File([f], name, { type: f.type, lastModified: f.lastModified });
  });
};
{% endraw %}
