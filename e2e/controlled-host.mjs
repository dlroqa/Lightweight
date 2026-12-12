// A model host the test controls, served over real HTTPS.
//
// The downloader fetches over https only and verifies the server's certificate
// as it does in production; the test trusts this host by handing the gateway a
// throwaway CA through `SSL_CERT_FILE`, never by turning verification off.
//
// What makes the test repeatable rather than timing-dependent is that the host
// never decides on its own how far a transfer gets. Each route has an
// *allowance* — the file offset it may send up to — and the test raises it
// explicitly. A transfer held at 25% stays at 25% for as long as the test is
// looking at it, so "the bar shows what the job reports" is checked against a
// value that is not moving.
//
// Per route, the host can also:
//   - answer with or without a Content-Length (`chunked`), to exercise the
//     unknown-size path;
//   - hold the response headers until released (`holdHeaders`), which keeps
//     the job in its "resolving" stage;
//   - cut the connection at an offset (`dropAt`), an interrupted transfer;
//   - honour `Range: bytes=N-` with a 206, which is what a resume asks for.
// Every request is recorded: its path, the Range it asked for, how many bytes
// were sent and whether the connection was cut or closed early.

import { createServer } from "node:https";

const CHUNK = 64 * 1024;

export class ControlledHost {
  /** `{ key, cert }` are PEM strings for the server's own certificate. */
  constructor({ key, cert, paceMs = 15 }) {
    this.routes = new Map();
    this.requests = [];
    this.paceMs = paceMs;
    this.waiters = new Set();
    this.server = createServer({ key, cert }, (req, res) => {
      this.#serve(req, res).catch((error) => {
        console.log(`  host: ${req.url}: ${error}`);
        res.destroy();
      });
    });
    // Handshakes that fail (an untrusted certificate) are counted, so the test
    // can prove the gateway refused the host rather than never reaching it.
    this.tlsErrors = 0;
    this.server.on("tlsClientError", () => {
      this.tlsErrors += 1;
      this.#notify();
    });
  }

  listen(port = 0) {
    return new Promise((resolve) => {
      this.server.listen(port, "127.0.0.1", () => resolve(this.server.address().port));
    });
  }

  close() {
    this.server.closeAllConnections?.();
    return new Promise((resolve) => this.server.close(() => resolve()));
  }

  /** Serve `bytes` at `path`. Returns the route, whose fields the test moves. */
  route(path, bytes, options = {}) {
    const route = {
      path,
      bytes,
      chunked: false,
      holdHeaders: false,
      dropAt: null,
      allowed: Number.POSITIVE_INFINITY,
      ...options,
    };
    this.routes.set(path, route);
    return route;
  }

  /** Let `path` send up to `offset` (a file offset), or to the end. */
  allow(path, offset = Number.POSITIVE_INFINITY) {
    this.routes.get(path).allowed = offset;
    this.#notify();
  }

  /** Release a route's held response headers. */
  releaseHeaders(path) {
    this.routes.get(path).holdHeaders = false;
    this.#notify();
  }

  /** Requests made for `path`, oldest first. */
  requestsFor(path) {
    return this.requests.filter((request) => request.path === path);
  }

  /** Resolve when `probe()` is true, re-checked on every change; reject after `timeout`. */
  until(what, probe, timeout) {
    if (probe()) return Promise.resolve();
    return new Promise((resolve, reject) => {
      const waiter = () => {
        if (!probe()) return;
        clearTimeout(timer);
        this.waiters.delete(waiter);
        resolve();
      };
      const timer = setTimeout(() => {
        this.waiters.delete(waiter);
        reject(new Error(`host: timed out waiting for ${what}`));
      }, timeout);
      this.waiters.add(waiter);
    });
  }

  #notify() {
    for (const waiter of [...this.waiters]) waiter();
  }

  async #changed() {
    await new Promise((resolve) => {
      const waiter = () => {
        this.waiters.delete(waiter);
        resolve();
      };
      this.waiters.add(waiter);
    });
  }

  async #serve(req, res) {
    const path = new URL(req.url, "https://host").pathname;
    const route = this.routes.get(path);
    const record = {
      path,
      // The query string is deliberately not recorded: the test puts a
      // stand-in token there and checks it never leaks, so it is kept out of
      // the host's own log as well.
      range: req.headers.range ?? null,
      status: 0,
      start: 0,
      sent: 0,
      cut: false,
      closedEarly: false,
      done: false,
    };
    this.requests.push(record);
    this.#notify();
    if (!route) {
      record.status = 404;
      res.writeHead(404).end();
      return;
    }

    let closed = false;
    res.on("close", () => {
      closed = true;
      if (!record.done) record.closedEarly = true;
      this.#notify();
    });

    while (route.holdHeaders && !closed) await this.#changed();
    if (closed) return;

    const size = route.bytes.length;
    const match = /^bytes=(\d+)-$/.exec(record.range ?? "");
    const start = match ? Number(match[1]) : 0;
    if (start >= size && size > 0) {
      record.status = 416;
      res.writeHead(416, { "Content-Range": `bytes */${size}` }).end();
      return;
    }
    record.start = start;
    const headers = { "Content-Type": "application/octet-stream", "Accept-Ranges": "bytes" };
    if (!route.chunked) headers["Content-Length"] = String(size - start);
    if (match) {
      record.status = 206;
      headers["Content-Range"] = `bytes ${start}-${size - 1}/${size}`;
      res.writeHead(206, headers);
    } else {
      record.status = 200;
      res.writeHead(200, headers);
    }
    res.flushHeaders();

    let offset = start;
    while (offset < size && !closed) {
      if (route.dropAt !== null && offset >= route.dropAt) {
        record.cut = true;
        this.#notify();
        res.socket?.destroy();
        return;
      }
      if (offset >= route.allowed) {
        await this.#changed();
        continue;
      }
      let end = Math.min(size, offset + CHUNK, route.allowed);
      if (route.dropAt !== null) end = Math.min(end, Math.max(route.dropAt, offset + 1));
      const slice = route.bytes.subarray(offset, end);
      const flushed = res.write(slice);
      offset = end;
      record.sent = offset - start;
      this.#notify();
      if (!flushed) await new Promise((resolve) => res.once("drain", resolve));
      if (this.paceMs > 0) await new Promise((resolve) => setTimeout(resolve, this.paceMs));
    }
    if (closed) return;
    record.done = true;
    res.end();
    this.#notify();
  }
}
