'use strict';

const net = require('net');

class BridgeError extends Error {
  constructor(message, tool, kind) {
    super(message);
    this.name = 'BridgeError';
    this.tool = tool;
    this.bridgeKind = kind || 'bridge';
  }
}

function readStdin() {
  return new Promise((resolve, reject) => {
    const chunks = [];
    process.stdin.on('data', (chunk) => chunks.push(chunk));
    process.stdin.on('end', () => resolve(Buffer.concat(chunks).toString('utf8')));
    process.stdin.on('error', reject);
  });
}

function flushStream(stream) {
  return new Promise((resolve) => {
    if (!stream || stream.writableEnded) {
      resolve();
      return;
    }
    stream.write('', () => resolve());
  });
}

function formatReturnValue(value) {
  if (value === undefined) {
    return null;
  }
  if (typeof value === 'string') {
    return value;
  }
  if (typeof value === 'object' && value !== null) {
    try {
      return JSON.stringify(value, null, 2);
    } catch (_) {
      return String(value);
    }
  }
  return String(value);
}

function normalizeStringArray(value, paramName) {
  if (typeof value === 'string') {
    return [value];
  }
  if (Array.isArray(value) && value.every((item) => typeof item === 'string')) {
    return value;
  }
  throw new BridgeError(`${paramName} must be a string or an array of strings`, 'validation', 'bridge');
}

async function main() {
  const rawBootstrap = await readStdin();
  const bootstrap = JSON.parse(rawBootstrap);
  const { code, ipc_port, ipc_token } = bootstrap;

  const socket = net.createConnection({ host: '127.0.0.1', port: ipc_port });
  socket.setNoDelay(true);

  let nextId = 1;
  const pending = new Map();
  let authResolve = null;
  let authReject = null;
  const authPromise = new Promise((resolve, reject) => {
    authResolve = resolve;
    authReject = reject;
  });

  let lineBuf = '';
  socket.on('data', (chunk) => {
    lineBuf += chunk.toString('utf8');
    let idx;
    while ((idx = lineBuf.indexOf('\n')) !== -1) {
      const line = lineBuf.slice(0, idx);
      lineBuf = lineBuf.slice(idx + 1);
      if (!line) continue;
      let msg;
      try {
        msg = JSON.parse(line);
      } catch (_) {
        continue;
      }
      if (msg.type === 'auth_ok') {
        if (authResolve) {
          authResolve();
          authResolve = null;
          authReject = null;
        }
        continue;
      }
      if (msg.type === 'auth_err') {
        if (authReject) {
          authReject(new Error(msg.message || 'IPC authentication failed'));
          authResolve = null;
          authReject = null;
        }
        continue;
      }
      if (msg.type === 'rpc_response' && pending.has(msg.id)) {
        const { resolve, reject, tool } = pending.get(msg.id);
        pending.delete(msg.id);
        if (msg.error) {
          reject(new BridgeError(msg.error.message || 'Bridge error', tool, msg.error.kind));
        } else {
          resolve(msg.result);
        }
      }
    }
  });

  socket.on('error', (err) => {
    if (authReject) {
      authReject(err);
      authResolve = null;
      authReject = null;
    }
    for (const { reject, tool } of pending.values()) {
      reject(new BridgeError(`IPC error: ${err.message}`, tool, 'bridge'));
    }
    pending.clear();
  });

  await new Promise((resolve, reject) => {
    socket.once('connect', resolve);
    socket.once('error', reject);
  });

  socket.write(JSON.stringify({ type: 'auth', token: ipc_token }) + '\n');
  await authPromise;

  function callBridge(tool, params) {
    return new Promise((resolve, reject) => {
      const id = nextId++;
      pending.set(id, { resolve, reject, tool });
      socket.write(JSON.stringify({ type: 'rpc', id, tool, params }) + '\n');
    });
  }

  const tools = Object.freeze({
    read_file(path, opts) {
      if (typeof path !== 'string' || path.length === 0) {
        return Promise.reject(new BridgeError('path must be a non-empty string', 'read_file', 'bridge'));
      }
      const options = opts && typeof opts === 'object' ? opts : {};
      return callBridge('read_file', {
        path,
        start_line: options.start_line ?? null,
        end_line: options.end_line ?? null,
      });
    },
    grep(queries, opts) {
      let normalized;
      try {
        normalized = normalizeStringArray(queries, 'queries');
      } catch (err) {
        return Promise.reject(err);
      }
      const options = opts && typeof opts === 'object' ? opts : {};
      return callBridge('grep', {
        queries: normalized,
        path: options.path ?? null,
      });
    },
    glob(patterns, opts) {
      let normalized;
      try {
        normalized = normalizeStringArray(patterns, 'patterns');
      } catch (err) {
        return Promise.reject(err);
      }
      const options = opts && typeof opts === 'object' ? opts : {};
      return callBridge('glob', {
        patterns: normalized,
        search_dir: options.search_dir ?? null,
        max_matches: options.max_matches ?? null,
        max_depth: options.max_depth ?? null,
        min_depth: options.min_depth ?? null,
      });
    },
    search_codebase(query, opts) {
      if (typeof query !== 'string' || query.length === 0) {
        return Promise.reject(new BridgeError('query must be a non-empty string', 'search_codebase', 'bridge'));
      }
      const options = opts && typeof opts === 'object' ? opts : {};
      return callBridge('search_codebase', {
        query,
        path_filters: Array.isArray(options.path_filters) ? options.path_filters : [],
        codebase_path: options.codebase_path ?? null,
      });
    },
  });

  globalThis.BridgeError = BridgeError;
  globalThis.tools = tools;

  const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
  let donePayload;
  try {
    let fn;
    try {
      fn = new AsyncFunction('tools', 'BridgeError', code);
    } catch (syntaxErr) {
      donePayload = {
        type: 'done',
        ok: false,
        kind: 'syntax',
        message: syntaxErr && syntaxErr.message ? String(syntaxErr.message) : String(syntaxErr),
        traceback: syntaxErr && syntaxErr.stack ? String(syntaxErr.stack) : '',
      };
    }

    if (!donePayload) {
      const returnValue = await fn(tools, BridgeError);
      donePayload = {
        type: 'done',
        ok: true,
        return_value: formatReturnValue(returnValue),
      };
    }
  } catch (err) {
    let kind = 'runtime';
    if (err instanceof SyntaxError) {
      kind = 'syntax';
    } else if (err instanceof BridgeError) {
      kind = err.bridgeKind === 'resource_limit' ? 'resource_limit' : 'bridge';
    }
    donePayload = {
      type: 'done',
      ok: false,
      kind,
      message: err && err.message ? String(err.message) : String(err),
      traceback: err && err.stack ? String(err.stack) : '',
    };
  }

  await flushStream(process.stdout);
  await flushStream(process.stderr);

  await new Promise((resolve) => {
    socket.end(JSON.stringify(donePayload) + '\n', resolve);
  });
  process.exit(0);
}

main().catch((err) => {
  process.stderr.write(String(err && err.stack ? err.stack : err) + '\n');
  process.exit(1);
});
