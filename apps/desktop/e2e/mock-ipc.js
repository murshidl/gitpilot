// Mocked Tauri IPC for Playwright click-throughs of the built web view (no Rust, no gh).
// Tests register handlers in window.__mock.handlers[command] = async (args) => result
// (throw an object {kind, message} for a command error) and push events with
// window.__mock.emit(channel, payload). Every invoke is recorded in window.__calls.
(() => {
  const callbacks = new Map();
  const listeners = {};
  let nextId = 1;
  window.__calls = [];
  window.__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: "main" }, currentWebview: { windowLabel: "main", label: "main" } },
    transformCallback(callback) {
      const id = nextId++;
      callbacks.set(id, callback);
      return id;
    },
    unregisterCallback(id) {
      callbacks.delete(id);
    },
    convertFileSrc: (p) => p,
    async invoke(cmd, args) {
      window.__calls.push({ cmd, args: JSON.parse(JSON.stringify(args ?? {})) });
      if (cmd === "plugin:event|listen") {
        (listeners[args.event] ||= []).push(args.handler);
        return args.handler;
      }
      if (cmd === "plugin:event|unlisten") return null;
      const handler = window.__mock.handlers[cmd];
      if (!handler) throw { kind: "error", message: `unmocked command ${cmd}` };
      return await handler(args ?? {});
    },
  };
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
    unregisterListener(event, id) {
      listeners[event] = (listeners[event] || []).filter((h) => h !== id);
    },
  };
  let confirmId = 100;
  const answers = new Map();
  window.__mock = {
    handlers: {},
    emit(event, payload) {
      for (const id of listeners[event] || []) callbacks.get(id)?.({ event, id, payload });
    },
    /** Engine-style confirmation: resolves with the user's answer from the modal. */
    confirm(opId, kind, prompt) {
      const id = ++confirmId;
      return new Promise((resolve) => {
        answers.set(id, resolve);
        window.__mock.emit("gitpilot://confirm", { id, opId, confirmation: { kind, prompt, default: false }, timeoutSecs: 600 });
      });
    },
    sleep: (ms) => new Promise((r) => setTimeout(r, ms)),
  };
  window.__mock.handlers.confirm_answer = async ({ id, accepted }) => {
    const resolve = answers.get(id);
    answers.delete(id);
    if (resolve) resolve(accepted);
    return !!resolve;
  };
  window.__mock.handlers.cancel_op = async () => true;
})();
