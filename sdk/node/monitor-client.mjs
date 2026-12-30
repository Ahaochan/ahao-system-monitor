import { spawn } from "node:child_process";

const REQUEST_LIMIT = 64 * 1024, RESPONSE_LIMIT = 8 * 1024 * 1024;
export class TransportError extends Error {}
export class RemoteError extends Error {
  constructor(error) {
    super(String(error.message ?? error.code ?? "remote error"));
    this.code = error.code;
  }
}

/** One instance per host. Spawns only when a request arrives. No listener or shell. */
export class MonitorClient {
  #exe; #args; #timeout; #backoff; #state = null; #config = null;
  #seq = 0; #next = 0; #failures = 0; #closed = false; #queue = Promise.resolve();

  constructor(executable, args = [], { timeoutMs = 10000, backoffMs = 250 } = {}) {
    if (!(timeoutMs > 0 && timeoutMs <= 120000 && backoffMs >= 0 && backoffMs <= 10000))
      throw new RangeError("invalid timeout/backoff milliseconds");
    this.#exe = executable; this.#args = [...args];
    this.#timeout = timeoutMs; this.#backoff = backoffMs;
  }
  #enqueue(fn) {
    const next = this.#queue.then(fn);
    this.#queue = next.catch(() => {});
    return next;
  }
  #abort(s, reason) {
    s.dead = true;
    if (s.pending) s.pending.finish(null, new TransportError(reason));
    if (!s.child.killed && s.child.exitCode === null) s.child.kill("SIGKILL");
  }
  #start() {
    const child = spawn(this.#exe, this.#args, { shell: false, windowsHide: true, stdio: ["pipe", "pipe", "ignore"] });
    const s = { child, pending: null, dead: false, done: null };
    this.#state = s;
    this.#seq = 0; // Correlation is per child; replay begins with the shortest ID.
    s.done = new Promise(resolve => child.once("close", () => {
      s.dead = true;
      if (s.pending) s.pending.finish(null, new TransportError("sidecar closed before replying"));
      resolve();
    }));
    child.on("error", e => this.#abort(s, "sidecar: " + e.message));
    child.stdin.on("error", () => this.#abort(s, "sidecar stdin closed"));
    child.stdout.on("error", () => this.#abort(s, "sidecar stdout closed"));
    child.stdout.on("data", chunk => {
      const p = s.pending;
      if (s.dead) return;
      if (!p) return this.#abort(s, "unsolicited sidecar output");
      p.size += chunk.length;
      if (p.size > RESPONSE_LIMIT) return this.#abort(s, "sidecar reply exceeds 8 MiB");
      const lf = chunk.indexOf(10);
      if (lf !== -1 && lf !== chunk.length - 1) return this.#abort(s, "unexpected trailing output");
      p.parts.push(chunk);
      if (lf === -1) return;
      try {
        const r = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(Buffer.concat(p.parts, p.size)));
        if (r?.v !== 2 || r.id !== p.id || typeof r.ok !== "boolean"
            || (r.ok ? !Object.hasOwn(r, "data") : !r.error || typeof r.error !== "object" || Array.isArray(r.error)))
          throw Error("invalid reply envelope or correlation ID");
        p.finish(r.data, r.ok ? null : new RemoteError(r.error));
      } catch (e) { this.#abort(s, e.message); }
    });
    return s;
  }
  #exchange(s, op, fields) {
    const id = String(++this.#seq);
    const line = Buffer.from(JSON.stringify({ ...fields, v: 2, id, op }) + "\n");
    if (line.length - 1 > REQUEST_LIMIT) throw new RangeError("request exceeds 64 KiB (JSON content)");
    if (s.dead) throw new TransportError("sidecar is no longer running");
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => this.#abort(s, op + ": timed out"), this.#timeout);
      s.pending = { id, parts: [], size: 0, finish: (data, error) => {
        clearTimeout(timer); s.pending = null; error ? reject(error) : resolve(data);
      } };
      try { s.child.stdin.write(line); }
      catch (e) { this.#abort(s, e.message); }
    });
  }
  async #wait(s, ms) {
    let timer;
    try { await Promise.race([s.done, new Promise(resolve => { timer = setTimeout(resolve, ms); })]); }
    finally { clearTimeout(timer); }
  }
  #request(op, fields) {
    return this.#enqueue(async () => {
      if (this.#closed) throw Error("client is closed");
      if (this.#next > performance.now()) throw new TransportError("sidecar cooling down");
      let fresh = false;
      try {
        if (!this.#state || this.#state.dead) {
          if (this.#state) await this.#wait(this.#state, 2000);
          const s = this.#start();
          fresh = true;
          // Explicit replacements can repair a stale saved configuration.
          if (this.#config !== null && op !== "configure") {
            try { await this.#exchange(s, "configure", this.#config); }
            catch (e) { throw new TransportError("could not restore last accepted configuration: " + e.message); }
          }
        }
        const data = await this.#exchange(this.#state, op, fields);
        this.#failures = 0;
        if (op === "configure") this.#config = fields;
        return data;
      } catch (e) {
        if (e instanceof RangeError || e instanceof RemoteError || e instanceof TypeError) {
          if (fresh && op === "configure" && this.#state) {
            const s = this.#state; this.#state = null;
            this.#abort(s, "closing unconfigured replacement"); await this.#wait(s, 2000);
          }
          throw e;
        }
        this.#next = performance.now() + Math.min(10000, this.#backoff * 2**Math.min(this.#failures++, 6));
        if (this.#state) {
          const s = this.#state; this.#state = null;
          this.#abort(s, "closing failed transport"); await this.#wait(s, 2000);
        }
        throw e;
      }
    });
  }
  hello() { return this.#request("hello", {}); }
  async configure(config = {}) {
    if (config === null || typeof config !== "object"
        || ![Object.prototype, null].includes(Object.getPrototypeOf(config)))
      throw new TypeError("configuration must be an object");
    if (Reflect.ownKeys(config).some(key => key !== "groups" && key !== "directories"))
      throw new RangeError("unknown configuration field; expected groups or directories");
    const { groups = [], directories = [] } = config;
    return this.#request("configure", structuredClone({ groups, directories }));
  }
  async sample(options = {}) {
    if (options === null || typeof options !== "object"
        || ![Object.prototype, null].includes(Object.getPrototypeOf(options)))
      throw new TypeError("sample options must be an object");
    if (Reflect.ownKeys(options).some(key => key !== "include_disk" && key !== "include_threads"))
      throw new RangeError("unknown sample option; expected include_disk or include_threads");
    const { include_disk = false, include_threads = false } = options;
    return this.#request("sample", { include_disk, include_threads });
  }
  async scanDisk(options = {}) {
    if (options === null || typeof options !== "object"
        || ![Object.prototype, null].includes(Object.getPrototypeOf(options)))
      throw new TypeError("scanDisk options must be an object");
    if (Reflect.ownKeys(options).some(key => key !== "names"))
      throw new RangeError("unknown scanDisk option; expected names");
    if (options.names !== undefined) {
      if (!Array.isArray(options.names))
        throw new TypeError("scanDisk names must be an array");
      return this.#request("scan_disk", { names: [...options.names] });
    }
    return this.#request("scan_disk", {});
  }
  close() {
    return this.#enqueue(async () => {
      if (this.#closed) return;
      this.#closed = true;
      const s = this.#state; this.#state = null;
      if (!s) return;
      try {
        await this.#exchange(s, "shutdown", {});
        s.child.stdin.end();
        await this.#wait(s, 1000);
      } catch { /* A failed shutdown is followed by termination of this child only. */ }
      finally { this.#abort(s, "client closed"); await this.#wait(s, 2000); }
    });
  }
}
