// The Web-shaped surface a function sees. Run once at boot, before the
// snapshot. `__ordo_native` is removed from the global object here, so the
// function's own code reaches the host only through what this file defines.
(function () {
  "use strict";
  const native = globalThis.__ordo_native;
  delete globalThis.__ordo_native;

  const SECRET = Symbol("ordo.secret");

  // A secret is a handle that names it. The value never enters the guest:
  // the host fills it in on the way out, for the secret's bound hosts only.
  // A handle from ctx.sealed holds the number of a sealed value an op
  // answered instead of a name; the host fills that in for any egress host.
  class SecretHandle {
    constructor(name, template, held) {
      this[SECRET] = { name: String(name), template: String(template), held };
      Object.freeze(this);
    }
    bearer() {
      return new SecretHandle(this[SECRET].name, "Bearer {}", this[SECRET].held);
    }
    template(t) {
      t = String(t);
      if (t.split("{}").length !== 2) {
        throw new TypeError("a secret template holds {} exactly once, where the value goes");
      }
      return new SecretHandle(this[SECRET].name, t, this[SECRET].held);
    }
    toString() {
      return "[secret " + this[SECRET].name + "]";
    }
    toJSON() {
      return this.toString();
    }
  }

  class Headers {
    constructor(init) {
      this._h = [];
      if (init instanceof Headers) {
        this._h = init._h.slice();
      } else if (Array.isArray(init)) {
        for (const [k, v] of init) this.append(k, v);
      } else if (init && typeof init === "object") {
        for (const k of Object.keys(init)) this.append(k, init[k]);
      }
    }
    append(k, v) {
      this._h.push([String(k).toLowerCase(), v instanceof SecretHandle ? v : String(v)]);
    }
    set(k, v) {
      this.delete(k);
      this.append(k, v);
    }
    delete(k) {
      k = String(k).toLowerCase();
      this._h = this._h.filter((p) => p[0] !== k);
    }
    get(k) {
      k = String(k).toLowerCase();
      const all = this._h.filter((p) => p[0] === k).map((p) => String(p[1]));
      return all.length ? all.join(", ") : null;
    }
    has(k) {
      return this.get(k) !== null;
    }
    entries() {
      return this._h.map((p) => [p[0], String(p[1])])[Symbol.iterator]();
    }
    [Symbol.iterator]() {
      return this.entries();
    }
    forEach(f) {
      for (const [k, v] of this.entries()) f(v, k, this);
    }
  }

  class Response {
    constructor(body, init) {
      init = init || {};
      this._body = body == null ? "" : String(body);
      this.status = init.status === undefined ? 200 : init.status | 0;
      this.statusText = init.statusText || "";
      this.headers = new Headers(init.headers);
      this.ok = this.status >= 200 && this.status < 300;
      this.url = init.url || "";
      this.bodyUsed = false;
    }
    async text() {
      this.bodyUsed = true;
      return this._body;
    }
    async json() {
      this.bodyUsed = true;
      return JSON.parse(this._body);
    }
  }

  class FetchRefused extends Error {
    constructor(code, message) {
      super(message);
      this.name = "FetchRefused";
      this.code = code;
    }
  }

  // The host refused to use a secret as an HMAC key: not listed, not
  // declared, or not set. `code` is the same reason word fetch gives.
  class SecretRefused extends Error {
    constructor(code, message) {
      super(message);
      this.name = "SecretRefused";
      this.code = code;
    }
  }

  function fetch(resource, init) {
    try {
      init = init || {};
      const url = typeof resource === "string" ? resource : String(resource && resource.url);
      const method = String(init.method || "GET").toUpperCase();
      const headers = [];
      for (const [k, v] of new Headers(init.headers)._h) {
        if (v instanceof SecretHandle && v[SECRET].held !== undefined) {
          headers.push([k, { held: v[SECRET].held, template: v[SECRET].template }]);
        } else if (v instanceof SecretHandle) {
          headers.push([k, { secret: v[SECRET].name, template: v[SECRET].template }]);
        } else {
          headers.push([k, { plain: v }]);
        }
      }
      // The body crosses as bytes: a string as UTF-8, a file or a buffer
      // as it is. A Blob with a type sends it as content-type, unless the
      // headers name one, as the Fetch standard does.
      let body = new Uint8Array(0);
      const b = init.body;
      if (b !== undefined && b !== null) {
        if (typeof b === "string") {
          body = new Uint8Array(native.utf8Encode(b));
        } else if (b instanceof Blob) {
          body = BLOBS.get(b).bytes;
          if (b.type && !headers.some((h) => h[0] === "content-type")) {
            headers.push(["content-type", { plain: b.type }]);
          }
        } else if (b instanceof ArrayBuffer || ArrayBuffer.isView(b)) {
          body = view(b, "fetch: the body");
        } else {
          throw new TypeError(
            "fetch: body must be a string, a Blob, an ArrayBuffer or a typed array (use JSON.stringify for an object)");
        }
      }
      const reply = native.fetch(JSON.stringify({ method, url, headers }), body.buffer, body.byteOffset, body.byteLength);
      if (reply.refused !== undefined) {
        const e = JSON.parse(reply.refused);
        return Promise.reject(new FetchRefused(e.code, e.message));
      }
      const r = JSON.parse(reply.ok);
      return Promise.resolve(
        new Response(r.body, { status: r.status, headers: r.headers, url })
      );
    } catch (e) {
      return Promise.reject(e);
    }
  }

  // A file. The bytes live here, out of reach of the function's code, so a
  // Blob cannot be changed after it is made; each read hands out a copy.
  const BLOBS = new WeakMap();
  function blobOf(bytes, type) {
    const o = Object.create(Blob.prototype);
    BLOBS.set(o, { bytes, type: type ? String(type).toLowerCase() : "" });
    return Object.freeze(o);
  }
  class Blob {
    constructor(parts, options) {
      const chunks = [];
      let n = 0;
      for (const p of parts === undefined ? [] : parts) {
        let u;
        if (p instanceof Blob) u = BLOBS.get(p).bytes;
        else if (p instanceof ArrayBuffer || ArrayBuffer.isView(p)) u = view(p, "Blob: a part");
        else u = new Uint8Array(native.utf8Encode(String(p)));
        chunks.push(u);
        n += u.length;
      }
      const all = new Uint8Array(n);
      let at = 0;
      for (const c of chunks) {
        all.set(c, at);
        at += c.length;
      }
      return blobOf(all, options && options.type);
    }
    get size() {
      return BLOBS.get(this).bytes.length;
    }
    get type() {
      return BLOBS.get(this).type;
    }
    async arrayBuffer() {
      return BLOBS.get(this).bytes.slice().buffer;
    }
    async bytes() {
      return BLOBS.get(this).bytes.slice();
    }
    async text() {
      return native.utf8Decode(BLOBS.get(this).bytes.buffer, BLOBS.get(this).bytes.byteOffset,
        BLOBS.get(this).bytes.byteLength, false, false);
    }
    slice(start, end, type) {
      const b = BLOBS.get(this).bytes;
      return blobOf(b.slice(start, end), type);
    }
  }

  // The host refused a file: not one of the call's arguments, not readable
  // by the caller, or over the call's cap. `code` is the reason word.
  class BlobRefused extends Error {
    constructor(code, message) {
      super(message);
      this.name = "BlobRefused";
      this.code = code;
    }
  }

  // `ctx.blob(input.file)`: the file a `blob` argument names, read by the
  // host as the person calling.
  function readBlob(file) {
    try {
      if (typeof file !== "string") {
        throw new TypeError("ctx.blob takes a blob argument's handle: pass input.<name>");
      }
      const r = native.blob(JSON.stringify({ handle: file }));
      if (r.refused !== undefined) {
        const e = JSON.parse(r.refused);
        return Promise.reject(new BlobRefused(e.code, e.message));
      }
      return Promise.resolve(blobOf(new Uint8Array(r.ok), JSON.parse(r.head).type));
    } catch (e) {
      return Promise.reject(e);
    }
  }

  // A sealed field an op answered. The value stays in the host; this
  // object only numbers it. ctx.sealed turns it into a handle for a header.
  const SEALED = new WeakMap();
  class Sealed {
    constructor() {
      throw new TypeError("a sealed value comes only from ctx.op");
    }
    toString() {
      return "[sealed]";
    }
    toJSON() {
      return "[sealed]";
    }
  }
  function sealedOf(n) {
    const o = Object.create(Sealed.prototype);
    SEALED.set(o, n);
    return Object.freeze(o);
  }

  // The host refused an op: not in uses, not open to the person, or the
  // op's own refusal. `code` is the reason word.
  class OpRefused extends Error {
    constructor(code, message) {
      super(message);
      this.name = "OpRefused";
      this.code = code;
    }
  }

  // `ctx.op(name, args)`: one op in the function's `uses`, run by the host
  // as the person calling. Resolves to its rows.
  function callOp(name, args) {
    try {
      if (typeof name !== "string") {
        throw new TypeError("ctx.op takes an op's name and its arguments: ctx.op(\"addTurn\", { ... })");
      }
      const a = args === undefined ? {} : args;
      if (a === null || typeof a !== "object" || Array.isArray(a)) {
        throw new TypeError("ctx.op: the arguments are an object of the op's parameters by name");
      }
      const r = native.op(JSON.stringify({ op: name, args: a }));
      if (r.refused !== undefined) {
        const e = JSON.parse(r.refused);
        return Promise.reject(new OpRefused(e.code, e.message));
      }
      const answer = JSON.parse(r.ok);
      for (const row of answer.rows) {
        if (row === null || typeof row !== "object") continue;
        for (const f of answer.sealed) {
          const v = row[f];
          if (v !== null && typeof v === "object" && typeof v.$sealed === "number") {
            row[f] = sealedOf(v.$sealed);
          }
        }
      }
      return Promise.resolve(answer.rows);
    } catch (e) {
      return Promise.reject(e);
    }
  }

  // `ctx.sealed(row.token)`: a handle for a header, filled in by the host.
  function sealed(v) {
    if (!SEALED.has(v)) {
      throw new TypeError("ctx.sealed takes a sealed field from a ctx.op answer");
    }
    return new SecretHandle("sealed", "{}", SEALED.get(v));
  }

  function show(v) {
    if (typeof v === "string") return v;
    if (v instanceof Error) return v.name + ": " + v.message;
    try {
      const s = JSON.stringify(v);
      return s === undefined ? String(v) : s;
    } catch (_) {
      return String(v);
    }
  }
  function logger(level) {
    return function (...args) {
      native.log(level, args.map(show).join(" "));
    };
  }
  const console = {
    debug: logger(0),
    log: logger(1),
    info: logger(1),
    warn: logger(2),
    error: logger(3),
  };

  function makeCtx(c) {
    const ctx = {
      tenant: c.tenant,
      function: c.function,
      version: c.version,
      runId: c.runId,
      // How the run was started: "call", "schedule" or "change".
      trigger: c.trigger,
      secret(name) {
        return new SecretHandle(name, "{}");
      },
      blob: readBlob,
      op: callOp,
      sealed,
      log: console.log,
    };
    return Object.freeze(ctx);
  }

  // Called by the engine for each call: the module's default export and the
  // envelope. Always resolves to a JSON string, so the host reads one shape.
  async function invoke(def, envText) {
    try {
      const env = JSON.parse(envText);
      const ctx = makeCtx(env.ctx || {});
      // A backfill's rows carry each sealed field as a handle the host
      // holds the value of (owner, 2026-11-30): the same object a sealed
      // field from ctx.op is, so ctx.sealed takes it and nothing reads it.
      const sealedFields = Array.isArray(env.sealedFields) ? env.sealedFields : [];
      if (sealedFields.length > 0 && env.input && Array.isArray(env.input.rows)) {
        for (const row of env.input.rows) {
          if (row === null || typeof row !== "object") continue;
          for (const f of sealedFields) {
            const v = row[f];
            if (v !== null && typeof v === "object" && typeof v.$sealed === "number") {
              row[f] = sealedOf(v.$sealed);
            }
          }
        }
      }
      let fn = null;
      let self = def;
      if (typeof def === "function") {
        fn = def;
        self = undefined;
      } else if (def && typeof def.call === "function") {
        fn = def.call;
      }
      if (!fn) {
        throw new TypeError("the module's default export has no call(input, ctx)");
      }
      const out = await fn.call(self, env.input, ctx);
      const s = JSON.stringify(out === undefined ? null : out);
      return '{"ok":' + s + "}";
    } catch (e) {
      const err = {
        message: e instanceof Error ? e.message : show(e),
        name: e instanceof Error ? e.name : "Error",
        stack: e instanceof Error && e.stack ? String(e.stack) : "",
      };
      if (e && typeof e.code === "string") err.code = e.code;
      return JSON.stringify({ error: err });
    }
  }

  // ---- Bytes, text and crypto. The byte work is native (`web.rs`); a range
  // crosses as (buffer, offset, length).

  class DOMException extends Error {
    constructor(message, name) {
      super(message === undefined ? "" : String(message));
      Object.defineProperty(this, "name", { value: name === undefined ? "Error" : String(name) });
    }
  }

  // A BufferSource as a Uint8Array over the same bytes.
  function view(x, what) {
    if (x instanceof ArrayBuffer) return new Uint8Array(x);
    if (ArrayBuffer.isView(x)) return new Uint8Array(x.buffer, x.byteOffset, x.byteLength);
    throw new TypeError(what + " must be an ArrayBuffer, a typed array or a DataView");
  }

  class TextEncoder {
    get encoding() {
      return "utf-8";
    }
    encode(input) {
      return new Uint8Array(native.utf8Encode(input === undefined ? "" : String(input)));
    }
    encodeInto(source, dest) {
      if (!(dest instanceof Uint8Array)) {
        throw new TypeError("TextEncoder.encodeInto: the destination must be a Uint8Array");
      }
      const r = native.utf8EncodeInto(String(source), dest.buffer, dest.byteOffset, dest.byteLength);
      return { read: r.read, written: r.written };
    }
  }

  const UTF8_LABELS = ["utf-8", "utf8", "unicode-1-1-utf-8", "unicode11utf8", "unicode20utf8", "x-unicode20utf8"];

  class TextDecoder {
    #fatal;
    #ignoreBOM;
    constructor(label, options) {
      const l = label === undefined ? "utf-8" : String(label).trim().toLowerCase();
      if (!UTF8_LABELS.includes(l)) {
        throw new RangeError('TextDecoder: "' + label + '" is not supported; only utf-8 is');
      }
      this.#fatal = !!(options && options.fatal);
      this.#ignoreBOM = !!(options && options.ignoreBOM);
    }
    get encoding() {
      return "utf-8";
    }
    get fatal() {
      return this.#fatal;
    }
    get ignoreBOM() {
      return this.#ignoreBOM;
    }
    decode(input, options) {
      if (options && options.stream) {
        throw new TypeError("TextDecoder: stream is not supported; decode the whole input at once");
      }
      if (input === undefined) return "";
      const u = view(input, "TextDecoder.decode: the input");
      return native.utf8Decode(u.buffer, u.byteOffset, u.byteLength, this.#fatal, this.#ignoreBOM);
    }
  }

  function notSupported(what) {
    return new DOMException(what, "NotSupportedError");
  }
  function algName(a) {
    return String(typeof a === "string" ? a : a && a.name).toUpperCase();
  }
  // SHA-1 stays for HMAC: some webhook senders still sign with it.
  const HASH_BLOCK_BITS = { "SHA-1": 512, "SHA-256": 512, "SHA-384": 1024, "SHA-512": 1024 };
  function hashName(a) {
    const n = algName(a);
    if (!(n in HASH_BLOCK_BITS)) {
      throw notSupported("unsupported hash " + n + "; SHA-1, SHA-256, SHA-384 and SHA-512 are supported");
    }
    return n;
  }
  function hmacOnly(a) {
    if (algName(a) !== "HMAC") {
      throw notSupported("unsupported algorithm " + algName(a) + "; HMAC is supported");
    }
  }

  // A key's bytes live here, out of the function's reach. A CryptoKey
  // object is only a handle. A key imported from a secret holds only the
  // secret's name: the host keeps the value and computes the HMAC.
  const KEYS = new WeakMap();
  class CryptoKey {
    constructor() {
      throw new TypeError("CryptoKey has no constructor; use crypto.subtle.importKey");
    }
  }
  function makeKey(bytes, hash, extractable, usages) {
    const k = Object.create(CryptoKey.prototype);
    const ro = (value) => ({ value, enumerable: true });
    Object.defineProperties(k, {
      type: ro("secret"),
      extractable: ro(!!extractable),
      algorithm: ro(Object.freeze({ name: "HMAC", hash: Object.freeze({ name: hash }), length: bytes.length * 8 })),
      usages: ro(Object.freeze(usages.slice())),
    });
    KEYS.set(k, { bytes, hash });
    return Object.freeze(k);
  }
  function makeSecretKey(secret, hash, usages) {
    const k = Object.create(CryptoKey.prototype);
    const ro = (value) => ({ value, enumerable: true });
    Object.defineProperties(k, {
      type: ro("secret"),
      extractable: ro(false),
      algorithm: ro(Object.freeze({ name: "HMAC", hash: Object.freeze({ name: hash }) })),
      usages: ro(Object.freeze(usages.slice())),
    });
    KEYS.set(k, { secret, hash });
    return Object.freeze(k);
  }
  // The secret a key names: a name, or a handle from ctx.secret(name).
  function secretName(keyData) {
    if (keyData instanceof SecretHandle) return keyData[SECRET].name;
    if (typeof keyData === "string" && keyData !== "") return keyData;
    throw new TypeError('importKey("secret", ...): name the secret, or pass ctx.secret(name)');
  }
  const hexOf = (u) => Array.from(u, (x) => x.toString(16).padStart(2, "0")).join("");
  // Sign (signature undefined) or verify with the host holding the key.
  function hostMac(k, data, signature) {
    const req = { secret: k.secret, hash: k.hash };
    if (signature !== undefined) req.signature = hexOf(signature);
    const reply = native.hostMac(JSON.stringify(req), data.buffer, data.byteOffset, data.byteLength);
    if (reply.refused !== undefined) {
      const e = JSON.parse(reply.refused);
      throw new SecretRefused(e.code, e.message);
    }
    return reply.ok;
  }
  function checkUsages(usages) {
    if (!Array.isArray(usages) || usages.length === 0) {
      throw new DOMException("key usages must name sign, verify or both", "SyntaxError");
    }
    for (const u of usages) {
      if (u !== "sign" && u !== "verify") {
        throw new DOMException("an HMAC key is for sign and verify, not " + u, "SyntaxError");
      }
    }
  }
  function keyFor(key, usage, algorithm) {
    hmacOnly(algorithm);
    const k = KEYS.get(key);
    if (!k) throw new TypeError("expected a CryptoKey");
    if (!key.usages.includes(usage)) {
      throw new DOMException("this key's usages do not include " + usage, "InvalidAccessError");
    }
    return k;
  }

  const subtle = {
    async digest(algorithm, data) {
      const h = hashName(algorithm);
      const u = view(data, "digest: the data");
      return native.digest(h, u.buffer, u.byteOffset, u.byteLength);
    },
    async importKey(format, keyData, algorithm, extractable, usages) {
      if (format === "secret") {
        hmacOnly(algorithm);
        const h = hashName(algorithm.hash);
        checkUsages(usages);
        if (extractable) {
          throw new DOMException(
            "importKey: a secret's key stays in the host, so it cannot be extractable; pass false",
            "InvalidAccessError");
        }
        if (algorithm.length !== undefined) {
          throw new DOMException("importKey: a secret's key takes no length", "DataError");
        }
        return makeSecretKey(secretName(keyData), h, usages);
      }
      if (format !== "raw") {
        throw notSupported('importKey: the raw and "secret" formats are supported');
      }
      hmacOnly(algorithm);
      const h = hashName(algorithm.hash);
      checkUsages(usages);
      const bytes = view(keyData, "importKey: the key").slice();
      if (bytes.length === 0) throw new DOMException("importKey: the key is empty", "DataError");
      if (algorithm.length !== undefined && algorithm.length !== bytes.length * 8) {
        throw new DOMException("importKey: length does not match the key", "DataError");
      }
      return makeKey(bytes, h, extractable, usages);
    },
    async generateKey(algorithm, extractable, usages) {
      hmacOnly(algorithm);
      const h = hashName(algorithm.hash);
      checkUsages(usages);
      const bits = algorithm.length === undefined ? HASH_BLOCK_BITS[h] : algorithm.length;
      if (!(bits > 0) || bits % 8 !== 0) throw notSupported("generateKey: length must be whole bytes");
      const bytes = new Uint8Array(bits / 8);
      native.fillRandom(bytes.buffer, 0, bytes.length);
      return makeKey(bytes, h, extractable, usages);
    },
    async exportKey(format, key) {
      if (format !== "raw") throw notSupported("exportKey: only the raw format is supported");
      const k = KEYS.get(key);
      if (!k) throw new TypeError("expected a CryptoKey");
      if (k.secret !== undefined) {
        throw new DOMException(
          "the key is secret " + k.secret + ", held by the host; its value never enters the function",
          "InvalidAccessError");
      }
      if (!key.extractable) throw new DOMException("the key is not extractable", "InvalidAccessError");
      return k.bytes.slice().buffer;
    },
    async sign(algorithm, key, data) {
      const k = keyFor(key, "sign", algorithm);
      const u = view(data, "sign: the data");
      if (k.secret !== undefined) return hostMac(k, u);
      return native.hmacSign(k.hash, k.bytes.buffer, 0, k.bytes.length, u.buffer, u.byteOffset, u.byteLength);
    },
    async verify(algorithm, key, signature, data) {
      const k = keyFor(key, "verify", algorithm);
      const s = view(signature, "verify: the signature");
      const u = view(data, "verify: the data");
      if (k.secret !== undefined) return new Uint8Array(hostMac(k, u, s))[0] === 1;
      return native.hmacVerify(
        k.hash, k.bytes.buffer, 0, k.bytes.length,
        s.buffer, s.byteOffset, s.byteLength,
        u.buffer, u.byteOffset, u.byteLength
      );
    },
  };

  function getRandomValues(array) {
    if (
      !ArrayBuffer.isView(array) ||
      array instanceof DataView ||
      array instanceof Float32Array ||
      array instanceof Float64Array
    ) {
      throw new DOMException("getRandomValues takes an integer typed array", "TypeMismatchError");
    }
    if (array.byteLength > 65536) {
      throw new DOMException("getRandomValues fills at most 65536 bytes at once", "QuotaExceededError");
    }
    native.fillRandom(array.buffer, array.byteOffset, array.byteLength);
    return array;
  }

  function randomUUID() {
    const b = new Uint8Array(16);
    native.fillRandom(b.buffer, 0, 16);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    const h = Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");
    return h.slice(0, 8) + "-" + h.slice(8, 12) + "-" + h.slice(12, 16) + "-" + h.slice(16, 20) + "-" + h.slice(20);
  }

  const crypto = Object.freeze({ getRandomValues, randomUUID, subtle: Object.freeze(subtle) });

  // `Uint8Array.prototype.toBase64` and `Uint8Array.fromBase64` (ES2026),
  // where the engine lacks them: a file goes to most APIs as base64 in JSON.
  function alphabet(options, what) {
    const a = options && options.alphabet !== undefined ? String(options.alphabet) : "base64";
    if (a !== "base64" && a !== "base64url") {
      throw new TypeError(what + ': alphabet is "base64" or "base64url"');
    }
    return a === "base64url";
  }
  if (typeof Uint8Array.prototype.toBase64 !== "function") {
    Object.defineProperty(Uint8Array.prototype, "toBase64", {
      value: function toBase64(options) {
        if (!(this instanceof Uint8Array)) throw new TypeError("toBase64: not a Uint8Array");
        const url = alphabet(options, "toBase64");
        return native.base64Encode(this.buffer, this.byteOffset, this.byteLength, url,
          !!(options && options.omitPadding));
      },
      writable: true,
      configurable: true,
    });
  }
  if (typeof Uint8Array.fromBase64 !== "function") {
    Object.defineProperty(Uint8Array, "fromBase64", {
      value: function fromBase64(text, options) {
        if (typeof text !== "string") throw new TypeError("fromBase64: the input must be a string");
        return new Uint8Array(native.base64Decode(text, alphabet(options, "fromBase64")));
      },
      writable: true,
      configurable: true,
    });
  }

  const define = (k, v) =>
    Object.defineProperty(globalThis, k, { value: v, writable: false, enumerable: false, configurable: false });
  define("fetch", fetch);
  define("Headers", Headers);
  define("Response", Response);
  define("Blob", Blob);
  define("console", console);
  define("TextEncoder", TextEncoder);
  define("TextDecoder", TextDecoder);
  define("DOMException", DOMException);
  define("CryptoKey", CryptoKey);
  define("crypto", crypto);
  define("__ordo_invoke", invoke);
})();
