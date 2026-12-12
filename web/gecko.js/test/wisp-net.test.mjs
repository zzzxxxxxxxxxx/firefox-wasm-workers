import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import vm from "node:vm";

const source = await readFile(
    new URL("../lib/wisp-net.js", import.meta.url),
    "utf8"
);

function createHarness(poolSize = 2) {
    const connections = [];
    const events = {
        connected: [],
        delivered: [],
        eof: [],
        errors: []
    };
    const timers = new Map();
    let nextTimer = 1;

    class FakeConnection {
        constructor(url) {
            this.url = url;
            this.streams = [];
            this.closed = false;
            connections.push(this);
        }

        create_stream(hostname, port) {
            const stream = {
                hostname,
                port,
                sent: [],
                closed: false,
                close(reason) {
                    this.closed = true;
                    this.closeReason = reason;
                },
                send(bytes) {
                    this.sent.push([...bytes]);
                }
            };
            this.streams.push(stream);
            return stream;
        }

        close() {
            this.closed = true;
        }
    }

    const context = {
        DNS: {
            lookup_addr() {
                return "example.test";
            }
        },
        HEAPU8: new Uint8Array(65536),
        LibraryManager: { library: {} },
        Module: {
            wispPoolSize: poolSize,
            wispUrl: "wss://wisp.example/",
            WispClientConnection: FakeConnection
        },
        _free() {},
        _malloc(size) {
            return size;
        },
        _wisp_deliver(id, ptr, length) {
            events.delivered.push({ id, length, ptr });
        },
        _wisp_set_connected(id) {
            events.connected.push(id);
        },
        _wisp_set_eof(id) {
            events.eof.push(id);
        },
        _wisp_set_error(id, errno) {
            events.errors.push({ id, errno });
        },
        clearTimeout(timer) {
            timers.delete(timer);
        },
        err() {},
        mergeInto(target, value) {
            Object.assign(target, value);
        },
        setTimeout(callback, delay) {
            const timer = nextTimer++;
            timers.set(timer, { callback, delay });
            return timer;
        }
    };
    vm.createContext(context);
    vm.runInContext(source, context);
    context.WISP = context.LibraryManager.library.$WISP;

    return {
        connections,
        context,
        events,
        timers,
        WISP: context.LibraryManager.library.$WISP
    };
}

function connect(harness, id) {
    harness.WISP.doConnect(id, 0x04030201, 443);
}

test("opens a bounded pool and balances connecting streams", () => {
    const harness = createHarness(2);

    connect(harness, 1);
    connect(harness, 2);
    connect(harness, 3);
    connect(harness, 4);

    assert.equal(harness.connections.length, 2);
    assert.equal(harness.context.Module.__wispPool, harness.WISP);
    assert.deepEqual(
        Array.from(harness.WISP.pool, (slot) => slot.activeStreams),
        [2, 2]
    );
    assert.deepEqual(
        Array.from(harness.WISP.pool, (slot) => slot.pending.length),
        [2, 2]
    );

    harness.connections[0].onopen();
    harness.connections[1].onopen();

    assert.equal(harness.connections[0].streams.length, 2);
    assert.equal(harness.connections[1].streams.length, 2);
    assert.deepEqual(Object.keys(harness.WISP.routes).sort(), ["1", "2", "3", "4"]);
});

test("routes sends and closes to the stream's owning connection", () => {
    const harness = createHarness(2);
    connect(harness, 10);
    connect(harness, 11);
    harness.connections[0].onopen();
    harness.connections[1].onopen();

    const first = harness.WISP.routes[10];
    const second = harness.WISP.routes[11];
    assert.notEqual(first.slot, second.slot);

    harness.WISP.doSend(10, 4, 3);
    harness.WISP.doSend(11, 8, 2);

    assert.equal(first.stream.sent.length, 1);
    assert.equal(second.stream.sent.length, 1);
    assert.equal(first.slot.activeStreams, 1);
    assert.equal(second.slot.activeStreams, 1);

    harness.WISP.doClose(10);
    assert.equal(first.stream.closed, true);
    assert.equal(second.stream.closed, false);
    assert.equal(first.slot.activeStreams, 0);
    assert.equal(second.slot.activeStreams, 1);
    assert.equal(harness.WISP.routes[10], undefined);
    assert.ok(harness.WISP.routes[11]);
});

test("one connection failure only tears down its own streams", () => {
    const harness = createHarness(2);
    connect(harness, 21);
    connect(harness, 22);
    harness.connections[0].onopen();
    harness.connections[1].onopen();

    const failedRoute = harness.WISP.routes[21];
    const survivingRoute = harness.WISP.routes[22];
    assert.notEqual(failedRoute.slot, survivingRoute.slot);

    failedRoute.slot.client.onerror();

    assert.deepEqual(harness.events.errors, [{ id: 21, errno: 111 }]);
    assert.equal(failedRoute.stream.closed, true);
    assert.equal(survivingRoute.stream.closed, false);
    assert.equal(harness.WISP.routes[21], undefined);
    assert.equal(harness.WISP.routes[22], survivingRoute);
    assert.equal(harness.timers.size, 1);
});

test("clamps the pool size and normalizes the WISP URL", () => {
    const harness = createHarness(0);
    harness.context.Module.wispUrl = "wss://wisp.example";
    connect(harness, 30);

    assert.equal(harness.WISP.pool.length, 16);
    assert.equal(harness.connections[0].url, "wss://wisp.example/");
});
