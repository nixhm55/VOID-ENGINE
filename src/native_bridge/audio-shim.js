(() => {
  if (!window.ipc || typeof window.ipc.postMessage !== 'function') return;
  if (window.voidAudio) return;

  let nextId = 1;
  const pending = new Map();
  const listeners = new Map();

  function call(method, args = {}) {
    return new Promise((resolve, reject) => {
      const id = `audio-${nextId++}`;
      pending.set(id, { resolve, reject });
      window.ipc.postMessage(JSON.stringify({ id, method, args }));
    });
  }

  window.__voidAudioReply = (message) => {
    if (!message || !message.id) return;
    const task = pending.get(String(message.id));
    if (!task) return;
    pending.delete(String(message.id));
    if (message.error) {
      const err = new Error(message.error);
      if (message.name) err.name = message.name;
      task.reject(err);
    } else {
      task.resolve(message.value);
    }
  };

  window.__voidAudioEvent = (payload) => {
    if (!payload || !payload.event) return;
    const set = listeners.get(payload.event);
    if (!set || set.size === 0) return;
    for (const cb of set) {
      try {
        cb(payload.detail);
      } catch (err) {
        console.error('[voidAudio] listener error:', err);
      }
    }
  };

  function on(event, callback) {
    if (typeof callback !== 'function') return () => {};
    let set = listeners.get(event);
    if (!set) {
      set = new Set();
      listeners.set(event, set);
    }
    set.add(callback);
    return () => set.delete(callback);
  }

  function off(event, callback) {
    const set = listeners.get(event);
    if (set) set.delete(callback);
  }

  const voidAudio = Object.freeze({
    version: '1.0.0',
    atmosSupported: Boolean(window.__voidAtmosSupported),
    nativeAtmosSupported: Boolean(window.__voidNativeAtmosSupported),
    play(source, options = {}) {
      const payload = typeof source === 'string' ? { ...options, source } : { ...(source || {}) };
      return call('audio.play', payload);
    },
    pause() {
      return call('audio.pause');
    },
    resume() {
      return call('audio.resume');
    },
    stop() {
      return call('audio.stop');
    },
    seek(positionSec) {
      return call('audio.seek', { positionSec: Number(positionSec) || 0 });
    },
    setVolume(volume) {
      return call('audio.setVolume', { volume: Number(volume) });
    },
    setEq(bands) {
      return call('audio.setEq', { bands: Array.isArray(bands) ? bands : [] });
    },
    setLoudnessNorm(enabled, targetLufs = -14.0) {
      return call('audio.setLoudnessNorm', { enabled: Boolean(enabled), targetLufs: Number(targetLufs) });
    },
    setLimiter(enabled) {
      return call('audio.setLimiter', { enabled: Boolean(enabled) });
    },
    setAtmosMode(mode) {
      return call('audio.setAtmosMode', { mode: String(mode || 'binaural') });
    },
    setAtmosEngine(engine) {
      return call('audio.setAtmosEngine', { engine: String(engine || 'vanta') });
    },
    setAtmosProfile(profile) {
      return call('audio.setAtmosProfile', { profile: String(profile || 'studio') });
    },
    setBitPerfect(enabled) {
      return call('audio.setBitPerfect', { enabled: Boolean(enabled) });
    },
    listOutputDevices() {
      return call('audio.listOutputDevices');
    },
    selectOutputDevice(deviceId) {
      return call('audio.selectOutputDevice', { deviceId: deviceId || null });
    },
    probeMetadata(source, headers = {}) {
      const payload = typeof source === 'string' ? { source, headers } : { ...(source || {}) };
      return call('audio.probeMetadata', payload);
    },
    getState() {
      return call('audio.getState');
    },
    preloadTrack(source) {
      const path = typeof source === 'string' ? source : (source && (source.source || source.path || source.url)) || '';
      return call('audio.preloadTrack', { source: String(path) });
    },
    saveLibrary(jsonString) {
      const serialized = typeof jsonString === 'string' ? jsonString : JSON.stringify(jsonString);
      return call('audio.saveLibrary', { json: serialized });
    },
    loadLibrary() {
      return call('audio.loadLibrary');
    },
    grantFolderAccess(suggestedDir) {
      const dir = typeof suggestedDir === 'string' && suggestedDir.trim() ? suggestedDir.trim() : null;
      return call('audio.grantFolderAccess', { suggestedDir: dir });
    },
    pickFiles(options = {}) {
      const payload = {
        multiple: options && typeof options.multiple === 'boolean' ? options.multiple : true,
        directories: Boolean(options && options.directories),
      };
      return call('audio.pickFiles', payload);
    },
    pickFolders(options = {}) {
      const payload = {
        multiple: options && typeof options.multiple === 'boolean' ? options.multiple : true,
      };
      return call('audio.pickFolders', payload);
    },
    on,
    off,
    onStateChange(cb) { return on('stateChange', cb); },
    onProgress(cb) { return on('progress', cb); },
    onTrackEnd(cb) { return on('trackEnd', cb); },
    onError(cb) { return on('error', cb); },
    onBufferUpdate(cb) { return on('bufferUpdate', cb); },
  });

  try {
    Object.defineProperty(window, 'voidAudio', {
      configurable: false,
      enumerable: true,
      writable: false,
      value: voidAudio,
    });
  } catch {
    window.voidAudio = voidAudio;
  }
})();
