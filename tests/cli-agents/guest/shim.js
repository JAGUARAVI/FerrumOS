'use strict';
// Replace Node's async stdout/stderr streams with synchronous fd writes.
// FerrumOS currently hangs in libuv's console-stream setup; the CLI itself
// only needs a writable stream.  This is loaded with `node -r` before the
// agent's entry point and does not alter its output bytes.
const fs = require('fs');
const { EventEmitter } = require('events');
class SyncStream extends EventEmitter {
  constructor(fd) {
    super();
    this.fd = fd;
    this.isTTY = false;
    this.columns = 120;
    this.rows = 40;
    this.writable = true;
    this.destroyed = false;
  }
  write(chunk, enc, cb) {
    let buf = typeof chunk === 'string' ? Buffer.from(chunk, enc || 'utf8') : chunk;
    if (!Buffer.isBuffer(buf)) buf = Buffer.from(String(buf), 'utf8');
    try {
      let off = 0;
      while (off < buf.length) off += fs.writeSync(this.fd, buf, off, buf.length - off);
    } catch (e) { /* EPIPE is not fatal for a diagnostic stream */ }
    if (typeof enc === 'function') enc();
    else if (typeof cb === 'function') cb();
    return true;
  }
  end() { this.writable = false; this.emit('finish'); }
  destroy() { this.destroyed = true; }
  cork() {}
  uncork() {}
  setDefaultEncoding() { return this; }
  getColorDepth() { return 1; }
  hasColors() { return false; }
  getWindowSize() { return [this.columns, this.rows]; }
  _destroy(err, cb) { if (cb) cb(err || null); }
}
Object.defineProperty(process, 'stdout', { value: new SyncStream(1), configurable: true, enumerable: true });
Object.defineProperty(process, 'stderr', { value: new SyncStream(2), configurable: true, enumerable: true });
