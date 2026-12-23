// ---------------------------------------------------------------------------
// Browser-API fakes for the node --test vm suites: the WebSocket the page opens and the timers it
// schedules.
// ---------------------------------------------------------------------------

// Fake WebSocket stand-in for the websocket.js vm tests. The class keeps one
// `instances` array per build, so each build creates a fresh class via
// `createFakeWebSocketClass()` and asserts against that build's sockets.
function createFakeWebSocketClass() {
  class FakeWebSocket {
    static instances = [];

    constructor(url) {
      this.url = url;
      this.sent = [];
      this.closed = false;
      this.onopen = null;
      this.onmessage = null;
      this.onclose = null;
      this.onerror = null;
      FakeWebSocket.instances.push(this);
    }

    send(payload) {
      this.sent.push(payload);
    }

    close() {
      this.closed = true;
    }

    emitOpen() {
      if (this.onopen) this.onopen();
    }

    emitClose(closeEvent) {
      if (this.onclose) this.onclose(closeEvent);
    }

    emitMessage(data) {
      if (this.onmessage) this.onmessage({data: JSON.stringify(data)});
    }

    // A binary frame's payload, as the page's `binaryType = 'arraybuffer'` delivers it.
    emitBinary(buffer) {
      if (this.onmessage) this.onmessage({data: buffer});
    }
  }

  return FakeWebSocket;
}

// Fake interval timers: setInterval records each live interval and clearInterval drops it. `live()` lists the
// intervals still running, so a test reads the cadence the code under test left behind.
function createTimerHarness() {
  const intervals = new Map();
  const cleared = [];
  let nextId = 1;
  return {
    intervals,
    cleared,
    live() {
      return Array.from(intervals.values());
    },
    setInterval(fn, ms) {
      const id = nextId++;
      intervals.set(id, {id, fn, ms});
      return id;
    },
    clearInterval(id) {
      cleared.push(id);
      intervals.delete(id);
    },
  };
}

module.exports = {createFakeWebSocketClass, createTimerHarness};
