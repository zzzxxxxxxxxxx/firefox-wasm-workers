// WISP TCP transport for the WasmFS socket backend (emsdk-patches/wisp_socket.h).
//
// Under WASMFS=1 the socket syscalls are C++ (libwasmfs), not JS -- so the old
// SOCKFS-based wisp shim (wisp-bridge.js + wisp-syscalls.js) can't attach. This
// --js-library instead provides the C-imported hooks the C++ SocketFile calls
// (wisp_open/connect/send/close) and, on incoming WISP DATA, calls back into
// the exported C delivery functions (_wisp_deliver / _wisp_set_connected /
// _wisp_set_eof / _wisp_set_error), each of which appends to the socket's rx
// buffer / flips state and wakes the C++ poll() futex.
//
// The WISP protocol itself (framing, v1/v2 negotiation, per-stream flow control
// via CONTINUE, extensions) is handled by @mercuryworkshop/wisp-js's
// ClientConnection, injected by the loader (js/index.ts) as
// Module.WispClientConnection. This library only bridges that client to the C++
// SocketFile contract: a pool of ClientConnections to the WISP server, with each
// C++ socket mapped to a wisp-js ClientStream keyed by the C++ socket id (which
// is monotonic and never reused, so it doubles as our stream map key). Each
// ClientConnection is a separate Worker session with its own connection,
// subrequest, and CPU budgets. The client's WebSockets live on the runtime main
// thread R; the hooks are __proxy:'sync' so they run there regardless of which
// Gecko pthread issued the syscall (matching the old SOCKFS-proxied-to-main
// model).

mergeInto(LibraryManager.library, {
  // --- DNS: keep the synthetic-IP <-> hostname map on the main thread R -------
  // gethostbyname() -> _emscripten_lookup_name allocates a fake 172.x IP and
  // records IP<->name in $DNS. Stock emscripten doesn't proxy it, so when Gecko
  // resolves on a DNS-resolver pthread the mapping lands in THAT worker's
  // (per-thread) $DNS, while wisp_connect (on R) reverse-looks-up an empty map
  // and WISP CONNECTs to the raw IP. Proxy it to R so the alloc and the reverse
  // lookup share one map. (Carried over from wisp-syscalls.js; still a JS
  // override since _emscripten_lookup_name is JS, not a WasmFS C++ syscall.)
  _emscripten_lookup_name__proxy: 'sync',
  _emscripten_lookup_name__deps: ['$UTF8ToString', '$DNS', '$inetPton4'],
  _emscripten_lookup_name: function (name) {
    return inetPton4(DNS.lookup_name(UTF8ToString(name)));
  },

  // --- WISP connection state + helpers (only ever touched on R) --------------
  $WISP__deps: ['$DNS'],
  $WISP: {
    pool: null,
    routes: {},
    url: '',
    ctor: null,
    defaultPoolSize: 16,
    maxPoolSize: 16,
    reconnectBaseMs: 250,
    reconnectMaxMs: 8000,

    // Lazily create the pool from Module.wispUrl / Module.wispPoolSize. Each
    // slot owns one ClientConnection. A finite pool is used even while every
    // slot is still connecting so a burst of new sockets does not serialize
    // behind the first handshake.
    setup: function () {
      if (WISP.pool) return true;
      var url = (typeof Module !== 'undefined') && Module.wispUrl;
      if (!url) { err('[wisp] Module.wispUrl unset; networking disabled'); return false; }
      var Ctor = (typeof Module !== 'undefined') && Module.WispClientConnection;
      if (!Ctor) { err('[wisp] Module.WispClientConnection unset; networking disabled'); return false; }
      // wisp-js requires the endpoint to end with a trailing slash; be lenient.
      if (url[url.length - 1] !== '/') url += '/';
      var requested = Number(Module.wispPoolSize);
      if (!isFinite(requested) || requested < 1) requested = WISP.defaultPoolSize;
      requested = Math.max(1, Math.min(WISP.maxPoolSize, Math.floor(requested)));
      WISP.url = url;
      WISP.ctor = Ctor;
      WISP.pool = [];
      for (var i = 0; i < requested; i++) {
        WISP.pool.push({
          index: i,
          client: null,
          ready: false,
          closed: true,
          generation: 0,
          pending: [],
          streams: {},
          activeStreams: 0,
          lastUsed: 0,
          failures: 0,
          retryAt: 0,
          reconnectTimer: null,
        });
      }
      Module.__wispPool = WISP;
      return true;
    },

    openSlot: function (slot, force) {
      if (!slot || slot.client) return slot;
      if (!force && slot.retryAt > Date.now()) return slot;
      if (slot.reconnectTimer) {
        clearTimeout(slot.reconnectTimer);
        slot.reconnectTimer = null;
      }
      slot.closed = false;
      slot.ready = false;
      slot.generation++;
      var generation = slot.generation;
      var client;
      try {
        // wisp-rs implements Wisp v1 only and does not negotiate wisp-v2.
        client = new WISP.ctor(WISP.url, { wisp_version: 1 });
      } catch (e) {
        err('[wisp] pool connection ' + slot.index + ' failed: ' + e);
        slot.closed = true;
        WISP.scheduleReconnect(slot);
        return slot;
      }
      slot.client = client;
      client.onopen = function () {
        if (slot.generation !== generation || slot.client !== client) return;
        slot.ready = true;
        slot.closed = false;
        slot.failures = 0;
        var pending = slot.pending;
        slot.pending = [];
        for (var i = 0; i < pending.length; i++) {
          try { pending[i].go(); } catch (e) {}
        }
      };
      client.onclose = function () {
        if (slot.generation === generation && slot.client === client) {
          WISP.teardown(slot, 0);
        }
      };
      client.onerror = function () {
        if (slot.generation === generation && slot.client === client) {
          WISP.teardown(slot, 111 /* ECONNREFUSED */);
        }
      };
      return slot;
    },

    scheduleReconnect: function (slot) {
      if (!slot || slot.client || slot.reconnectTimer) return;
      slot.failures++;
      var delay = Math.min(
        WISP.reconnectMaxMs,
        WISP.reconnectBaseMs * Math.pow(2, Math.min(8, slot.failures - 1))
      );
      slot.retryAt = Date.now() + delay;
      slot.reconnectTimer = setTimeout(function () {
        slot.reconnectTimer = null;
        if (!slot.client && Date.now() >= slot.retryAt) WISP.openSlot(slot, true);
      }, delay);
    },

    ensurePool: function () {
      if (!WISP.setup()) return false;
      for (var i = 0; i < WISP.pool.length; i++) {
        if (!WISP.pool[i].client) WISP.openSlot(WISP.pool[i]);
      }
      return true;
    },

    pickSlot: function () {
      var best = null;
      var bestReady = false;
      for (var i = 0; i < WISP.pool.length; i++) {
        var slot = WISP.pool[i];
        if (!slot.client || slot.closed) continue;
        if (!best) {
          best = slot;
          bestReady = slot.ready;
          continue;
        }
        if (slot.ready !== bestReady) {
          if (slot.ready) { best = slot; bestReady = true; }
          continue;
        }
        if (slot.activeStreams < best.activeStreams ||
            (slot.activeStreams === best.activeStreams && slot.lastUsed < best.lastUsed)) {
          best = slot;
        }
      }
      if (best) {
        best.lastUsed = Date.now();
        return best;
      }
      // Every slot is waiting out a backoff. Open the earliest one now rather
      // than failing browser requests just because the pool is recovering.
      var earliest = WISP.pool[0];
      for (var j = 1; j < WISP.pool.length; j++) {
        if (WISP.pool[j].retryAt < earliest.retryAt) earliest = WISP.pool[j];
      }
      WISP.openSlot(earliest, true);
      earliest.lastUsed = Date.now();
      return earliest;
    },

    teardown: function (slot, errno) {
      if (!slot || (!slot.client && slot.closed)) return;
      slot.generation++;
      slot.ready = false;
      slot.closed = true;
      slot.client = null;
      var ids = Object.keys(slot.streams);
      for (var i = 0; i < ids.length; i++) {
        var id = ids[i] >>> 0;
        var route = WISP.routes[id];
        if (route && route.slot === slot) {
          delete WISP.routes[id];
          if (route.stream && typeof route.stream.close === 'function') {
            try { route.stream.close(); } catch (e) {}
          }
          try { errno ? _wisp_set_error(id, errno) : _wisp_set_eof(id); } catch (e) {}
        }
      }
      slot.streams = {};
      slot.activeStreams = 0;
      var pending = slot.pending;
      slot.pending = [];
      for (var j = 0; j < pending.length; j++) {
        try { pending[j].go(errno || 111 /* ECONNREFUSED */); } catch (e) {}
      }
      WISP.scheduleReconnect(slot);
    },
    doConnect: function (id, ipBe, port) {
      if (!WISP.ensurePool()) { try { _wisp_set_error(id, 111 /* ECONNREFUSED */); } catch (e) {} return; }
      var slot = WISP.pickSlot();
      slot.activeStreams++;
      // ipBe is network order; on little-endian wasm byte 0 is the first octet.
      var dotted = (ipBe & 0xff) + '.' + ((ipBe >>> 8) & 0xff) + '.' +
                   ((ipBe >>> 16) & 0xff) + '.' + ((ipBe >>> 24) & 0xff);
      var host = dotted;
      try { if (DNS.lookup_addr) { var nm = DNS.lookup_addr(dotted); if (nm) host = nm; } } catch (e) {}
      // `failed` is set (with an errno) if the handshake collapsed while this
      // connect was still queued (teardown calls the pending thunk with an arg).
      var go = function (failed) {
        if (failed || slot.closed || !slot.client || !slot.ready) {
          if (slot.activeStreams > 0) slot.activeStreams--;
          try { _wisp_set_error(id, failed || 111 /* ECONNREFUSED */); } catch (e) {}
          return;
        }
        var stream;
        try { stream = slot.client.create_stream(host, port & 0xffff); }
        catch (e) {
          err('[wisp] create_stream failed: ' + e);
          if (slot.activeStreams > 0) slot.activeStreams--;
          try { _wisp_set_error(id, 111); } catch (e2) {}
          return;
        }
        slot.streams[id] = stream;
        WISP.routes[id] = { slot: slot, stream: stream };
        stream.onmessage = function (bytes) {
          var u8 = (bytes instanceof Uint8Array) ? bytes : new Uint8Array(bytes);
          var n = u8.length;
          if (n > 0) {
            // Copy the payload into the wasm heap; _wisp_deliver appends it to the
            // socket's rx buffer (under the File lock) and wakes the poll() futex.
            var ptr = _malloc(n);
            HEAPU8.set(u8, ptr);
            try { _wisp_deliver(id, ptr, n); } finally { _free(ptr); }
          }
        };
        // wisp-js calls onclose(reason) when the server sends CLOSE for this stream.
        stream.onclose = function () {
          var route = WISP.routes[id];
          if (!route || route.stream !== stream) return;
          delete WISP.routes[id];
          if (slot.streams[id] === stream) delete slot.streams[id];
          if (slot.activeStreams > 0) slot.activeStreams--;
          try { _wisp_set_eof(id); } catch (e) {}
        };
        // WISP TCP doesn't ack connects; treat the stream as connected once CONNECT
        // is sent (matches the old shim's optimistic OPEN). Necko's poll then sees
        // POLLOUT and proceeds.
        try { _wisp_set_connected(id); } catch (e) {}
      };
      if (slot.ready) go(); else slot.pending.push({ go: go });
    },
    doSend: function (id, ptr, len) {
      var route = WISP.routes[id];
      if (!route) return;
      // Copy out of the heap: wisp-js may buffer the reference (per-stream flow
      // control) and send it after this sync-proxied call returns, by which point
      // the heap view is no longer valid.
      route.stream.send(HEAPU8.slice(ptr, ptr + len));
    },
    doClose: function (id) {
      var route = WISP.routes[id];
      if (!route) return;
      delete WISP.routes[id];
      if (route.slot.streams[id] === route.stream) delete route.slot.streams[id];
      if (route.slot.activeStreams > 0) route.slot.activeStreams--;
      try { route.stream.close(); } catch (e) {}
    },
  },

  // --- C++ -> JS hooks (proxied to R, where the WebSocket lives) -------------
  wisp_open__proxy: 'sync',
  wisp_open__deps: ['$WISP'],
  wisp_open: function (id) { WISP.ensurePool(); },

  wisp_connect__proxy: 'sync',
  wisp_connect__deps: ['$WISP'],
  wisp_connect: function (id, ipBe, port) { WISP.doConnect(id >>> 0, ipBe >>> 0, port >>> 0); },

  wisp_send__proxy: 'sync',
  wisp_send__deps: ['$WISP'],
  wisp_send: function (id, ptr, len) { WISP.doSend(id >>> 0, ptr, len); },

  wisp_close__proxy: 'sync',
  wisp_close__deps: ['$WISP'],
  wisp_close: function (id) { WISP.doClose(id >>> 0); },
});
