// Soundboard tab: data of the active guild's soundboard and the calls that
// change it or play it. The server API, the shell commands and the timers are
// injected, so the whole flow runs under node:test
// (dev/tests/soundboard-store.test.mjs); views/soundboard.js wires the real
// ones and paints.
//
// `deps`:
//   request(guildId, method, path, body) -> Promise of the answer body; a
//     refusal rejects with an Error carrying `code` and `status` (apiForGuild)
//   command(name, payload) -> Promise of the shell command's answer; a refusal
//     rejects with the command's error (a string under Tauri)
//   context() -> { guildId, role, guestMode, sessionMode } of the active guild
//   schedule(fn, ms) / cancel(timer) -> timers of the coalesced re-read
//
// Every write answers `{ ok: true }` or `{ ok: false, code, message }`; the
// view shows `message` when there is one.

import {
  accessOf,
  cacheStateOf,
  checkRefusal,
  clampVolume,
  commandErrorCode,
  entryBody,
  ERROR_MESSAGES,
  errorMessage,
  lostShortcuts,
  moveCategory as moveCategoryIn,
  moveEntry as moveEntryIn,
  normalizeSoundboard,
  orderBody,
  playErrorMessage,
  validCategoryName,
} from './soundboard-model.js';

const RELOAD_DELAY_MS = 300;

const TRANSPORT_COMMANDS = {
  stop: 'soundboard_stop',
  pause_toggle: 'soundboard_pause_toggle',
  replay: 'soundboard_replay',
  next: 'soundboard_next',
  previous: 'soundboard_previous',
};

function emptyPlayback() {
  return { playing: [], mode: 'cut' };
}

function entryPath(itemId) {
  return `/overlay/soundboard/entries/${encodeURIComponent(itemId)}`;
}

function categoryPath(categoryId) {
  return `/overlay/soundboard/categories/${encodeURIComponent(categoryId)}`;
}

function failure(code, message) {
  return { ok: false, code, message };
}

const OK = Object.freeze({ ok: true });
// A write whose guild was left while it ran: nothing to show.
const GUILD_LEFT = Object.freeze({ ok: false, code: 'guild_changed', message: null });

function normalizedAccelerator(value) {
  if (typeof value !== 'string') {
    return null;
  }
  const trimmed = value.trim();
  return trimmed || null;
}

export function createSoundboardStore(deps) {
  const { request, command, context } = deps;
  const schedule = deps.schedule || ((fn, ms) => setTimeout(fn, ms));
  const cancel = deps.cancel || ((timer) => clearTimeout(timer));

  const listeners = new Set();
  // The newest read: an older one that lands later paints nothing.
  let loadToken = null;
  let reloadTimer = null;
  let readOnlyRefused = false;

  const store = {
    guildId: null,
    loaded: false,
    loading: false,
    error: null,
    errorCode: null,
    soundboard: normalizeSoundboard(null),
    playback: emptyPlayback(),
    cache: { items: {} },
    conflicts: [],

    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },

    access() {
      return accessOf({ ...context(), errorCode: store.errorCode, readOnlyRefused });
    },

    lostCount() {
      return lostShortcuts(store.conflicts).length;
    },

    // Reads the soundboard of the active guild when it is not the one held,
    // and never for a guest (the server refuses them). A failed first read is
    // not retried on every paint: `load` does it on demand.
    ensureLoaded() {
      const { guildId } = context();
      if (!guildId || accessOf(context()) === 'unavailable') {
        return Promise.resolve();
      }
      // A read of this guild already started: it loads, landed or failed.
      if (store.guildId === guildId) {
        return Promise.resolve();
      }
      return store.load(guildId);
    },

    async load(guildId = store.guildId) {
      if (!guildId) {
        return;
      }
      const token = {};
      loadToken = token;
      if (guildId !== store.guildId) {
        adopt(guildId);
      }
      store.loading = true;
      try {
        const body = await request(guildId, 'GET', '/overlay/soundboard');
        if (token !== loadToken || guildId !== store.guildId) {
          return;
        }
        store.soundboard = normalizeSoundboard(body);
        store.loaded = true;
        store.error = null;
        store.errorCode = null;
      } catch (error) {
        if (token !== loadToken || guildId !== store.guildId) {
          return;
        }
        // A failed refresh keeps the sounds already shown.
        store.error = errorMessage(error);
        store.errorCode = (error && error.code) || null;
      } finally {
        if (token === loadToken) {
          store.loading = false;
        }
      }
      emit('data');
    },

    // Coalesced re-read: several hints in a row give one request.
    reloadSoon() {
      if (!store.guildId) {
        return;
      }
      cancel(reloadTimer);
      const guildId = store.guildId;
      reloadTimer = schedule(() => {
        reloadTimer = null;
        if (guildId === store.guildId) {
          return store.load(guildId);
        }
        return undefined;
      }, RELOAD_DELAY_MS);
    },

    // `overlay://soundboard-changed` `{ guildId }`: the shell finished its own
    // sync after a server `soundboard.changed`.
    handleSoundboardChanged(payload) {
      if (payload && payload.guildId && payload.guildId === store.guildId && store.loaded) {
        store.reloadSoon();
      }
    },

    // `overlay://board-changed`: a board media deleted leaves every soundboard
    // by cascade, and an edit may rename a sound. Only those re-read.
    handleBoardChanged(payload) {
      if (!payload || payload.guildId !== store.guildId || !store.loaded) {
        return;
      }
      const { itemId, change } = payload;
      if (!itemId || (change !== 'added' && change !== 'updated' && change !== 'deleted')) {
        store.reloadSoon();
        return;
      }
      if (change !== 'added' && store.soundboard.entries.some((entry) => entry.itemId === itemId)) {
        store.reloadSoon();
      }
    },

    setVolume(itemId, value) {
      return write(async (guildId) => {
        const entry = entryOf(itemId);
        if (!entry) {
          return failure('item_not_found', ERROR_MESSAGES.item_not_found);
        }
        const volume = clampVolume(value);
        if (volume === entry.volume) {
          return OK;
        }
        const previous = entry.volume;
        const body = entryBody(entry, { volume });
        entry.volume = volume;
        emit('data');
        try {
          const answer = await request(guildId, 'PUT', entryPath(itemId), body);
          if (guildId !== store.guildId) {
            return GUILD_LEFT;
          }
          // A newer change of this volume is on its way: its answer is the
          // one to keep.
          if (entry.volume === volume && applyEntryAnswer(itemId, answer)) {
            emit('data');
          }
          return OK;
        } catch (error) {
          if (guildId === store.guildId && entry.volume === volume) {
            entry.volume = previous;
            emit('data');
          }
          throw error;
        }
      });
    },

    setShortcut(itemId, value) {
      return write(async (guildId) => {
        const entry = entryOf(itemId);
        if (!entry) {
          return failure('item_not_found', ERROR_MESSAGES.item_not_found);
        }
        const accelerator = normalizedAccelerator(value);
        if (accelerator === (entry.accelerator ?? null)) {
          return OK;
        }
        if (accelerator) {
          const refusal = await check({ accelerator, itemId });
          if (refusal) {
            return refusal;
          }
        }
        const answer = await request(guildId, 'PUT', entryPath(itemId), entryBody(entry, { accelerator }));
        if (guildId !== store.guildId) {
          return GUILD_LEFT;
        }
        entry.accelerator = accelerator;
        applyEntryAnswer(itemId, answer);
        emit('data');
        return OK;
      });
    },

    setCategoryShortcut(categoryId, value) {
      return write(async (guildId) => {
        const category = categoryOf(categoryId);
        if (!category) {
          return failure('category_not_found', ERROR_MESSAGES.category_not_found);
        }
        const accelerator = normalizedAccelerator(value);
        if (accelerator === (category.randomAccelerator ?? null)) {
          return OK;
        }
        if (accelerator) {
          const refusal = await check({ accelerator, categoryId });
          if (refusal) {
            return refusal;
          }
        }
        const answer = await request(guildId, 'PATCH', categoryPath(categoryId), { randomAccelerator: accelerator });
        if (guildId !== store.guildId) {
          return GUILD_LEFT;
        }
        category.randomAccelerator = accelerator;
        applyCategoryAnswer(categoryId, answer);
        emit('data');
        return OK;
      });
    },

    addSound(itemId, categoryId = null) {
      return write(async (guildId) => {
        if (entryOf(itemId)) {
          // A PUT would reset the settings of the sound already there.
          return failure('already_added', 'Ce son est déjà dans ta soundboard.');
        }
        if (store.soundboard.entries.length >= store.soundboard.limits.entries) {
          return failure('soundboard_full', ERROR_MESSAGES.soundboard_full);
        }
        const answer = await request(guildId, 'PUT', entryPath(itemId), { categoryId: categoryId || null, volume: 100, accelerator: null });
        if (guildId !== store.guildId) {
          return GUILD_LEFT;
        }
        const added = answer && answer.entry;
        if (added && added.itemId === itemId && added.item && !entryOf(itemId)) {
          const known = categoryId && categoryOf(categoryId) ? categoryId : null;
          store.soundboard.entries.push({ ...added, categoryId: added.categoryId ?? known, position: store.soundboard.entries.length });
          emit('data');
        } else {
          // Without the item summary (title, artwork) the sound cannot be
          // painted: read the soundboard again.
          await store.load(guildId);
        }
        return OK;
      });
    },

    removeSound(itemId) {
      return write(async (guildId) => {
        const index = store.soundboard.entries.findIndex((entry) => entry.itemId === itemId);
        if (index === -1) {
          return OK;
        }
        const [removed] = store.soundboard.entries.splice(index, 1);
        emit('data');
        try {
          await request(guildId, 'DELETE', entryPath(itemId));
          return guildId === store.guildId ? OK : GUILD_LEFT;
        } catch (error) {
          if (guildId === store.guildId && !entryOf(itemId)) {
            store.soundboard.entries.splice(Math.min(index, store.soundboard.entries.length), 0, removed);
            emit('data');
          }
          throw error;
        }
      });
    },

    createCategory(value) {
      return write(async (guildId) => {
        const name = validCategoryName(value);
        if (!name.ok) {
          return failure('invalid_name', name.message);
        }
        if (store.soundboard.categories.length >= store.soundboard.limits.categories) {
          return failure('soundboard_categories_full', ERROR_MESSAGES.soundboard_categories_full);
        }
        const answer = await request(guildId, 'POST', '/overlay/soundboard/categories', { name: name.name });
        if (guildId !== store.guildId) {
          return GUILD_LEFT;
        }
        const category = answer && answer.category;
        if (category && category.id) {
          store.soundboard.categories.push({ randomAccelerator: null, ...category, position: store.soundboard.categories.length });
          emit('data');
        } else {
          await store.load(guildId);
        }
        return OK;
      });
    },

    renameCategory(categoryId, value) {
      return write(async (guildId) => {
        const category = categoryOf(categoryId);
        if (!category) {
          return failure('category_not_found', ERROR_MESSAGES.category_not_found);
        }
        const name = validCategoryName(value);
        if (!name.ok) {
          return failure('invalid_name', name.message);
        }
        if (name.name === category.name) {
          return OK;
        }
        const answer = await request(guildId, 'PATCH', categoryPath(categoryId), { name: name.name });
        if (guildId !== store.guildId) {
          return GUILD_LEFT;
        }
        category.name = name.name;
        applyCategoryAnswer(categoryId, answer);
        emit('data');
        return OK;
      });
    },

    deleteCategory(categoryId) {
      return write(async (guildId) => {
        if (!categoryOf(categoryId)) {
          return OK;
        }
        // Its sounds stay, unsorted, like the server does.
        store.soundboard.categories = store.soundboard.categories.filter((category) => category.id !== categoryId);
        for (const entry of store.soundboard.entries) {
          if (entry.categoryId === categoryId) {
            entry.categoryId = null;
          }
        }
        emit('data');
        try {
          await request(guildId, 'DELETE', categoryPath(categoryId));
          return guildId === store.guildId ? OK : GUILD_LEFT;
        } catch (error) {
          if (guildId === store.guildId) {
            await store.load(guildId);
          }
          throw error;
        }
      });
    },

    moveEntry(itemId, target) {
      return write(async (guildId) => {
        const moving = entryOf(itemId);
        const moved = moving ? moveEntryIn(store.soundboard, itemId, target) : null;
        if (!moved) {
          return OK;
        }
        const body = moved.categoryChanged ? entryBody(moving, { categoryId: target.categoryId ?? null }) : null;
        store.soundboard = moved.soundboard;
        emit('data');
        return saveOrder(guildId, async () => {
          if (body) {
            await request(guildId, 'PUT', entryPath(itemId), body);
          }
        });
      });
    },

    moveCategory(categoryId, beforeCategoryId) {
      return write(async (guildId) => {
        const moved = moveCategoryIn(store.soundboard, categoryId, beforeCategoryId ?? null);
        if (!moved) {
          return OK;
        }
        store.soundboard = moved;
        emit('data');
        return saveOrder(guildId);
      });
    },

    // Favorites are the board's own (`item.favorite`), shared with the board.
    toggleFavorite(itemId) {
      return write(async (guildId) => {
        const entry = entryOf(itemId);
        if (!entry || !entry.item) {
          return failure('item_not_found', ERROR_MESSAGES.item_not_found);
        }
        const previous = Boolean(entry.item.favorite);
        entry.item.favorite = !previous;
        emit('data');
        try {
          const answer = await request(guildId, 'PUT', `/overlay/media-board/items/${encodeURIComponent(itemId)}/favorite`, { favorite: !previous });
          if (guildId === store.guildId && answer && typeof answer.favorite === 'boolean' && answer.favorite !== entry.item.favorite) {
            entry.item.favorite = answer.favorite;
            emit('data');
          }
          return guildId === store.guildId ? { ok: true, favorite: entry.item.favorite } : GUILD_LEFT;
        } catch (error) {
          if (guildId === store.guildId) {
            entry.item.favorite = previous;
            emit('data');
          }
          throw error;
        }
      });
    },

    play(itemId) {
      return run('soundboard_play', { itemId }, { failed: cacheStateOf(store.cache, itemId) === 'failed' });
    },

    transport(action) {
      const name = TRANSPORT_COMMANDS[action];
      if (!name) {
        return Promise.resolve(failure('unknown_action', 'Commande inconnue.'));
      }
      return run(name, {}, action === 'next' || action === 'previous' ? pickContext(null) : {});
    },

    random(categoryId) {
      return run('soundboard_random', { categoryId: categoryId || null }, pickContext(categoryId || null));
    },

    // Reads the engine state, the cache and the lost shortcuts once; the
    // shell's events keep them current afterwards. A shell without these
    // commands leaves the defaults.
    async refreshRealtime() {
      const [playback, cache, conflicts] = await Promise.allSettled([
        command('soundboard_playback_get', {}),
        command('soundboard_cache_get', {}),
        command('shortcut_conflicts_get', {}),
      ]);
      if (playback.status === 'fulfilled') {
        store.applyPlayback(playback.value);
      }
      if (cache.status === 'fulfilled') {
        store.applyCache(cache.value);
      }
      if (conflicts.status === 'fulfilled') {
        store.applyConflicts(conflicts.value);
      }
    },

    applyPlayback(payload) {
      store.playback =
        payload && Array.isArray(payload.playing)
          ? { playing: payload.playing, mode: payload.mode === 'overlap' ? 'overlap' : 'cut' }
          : emptyPlayback();
      emit('playback');
    },

    applyCache(payload) {
      store.cache = payload && payload.items && typeof payload.items === 'object' ? { items: payload.items } : { items: {} };
      emit('cache');
    },

    applyConflicts(payload) {
      store.conflicts = Array.isArray(payload) ? payload : [];
      emit('conflicts');
    },
  };

  function emit(kind) {
    for (const listener of [...listeners]) {
      listener(kind);
    }
  }

  // A new guild: nothing of the previous one stays on screen. No event here:
  // the view asks for the new guild while it paints, and paints this state.
  function adopt(guildId) {
    cancel(reloadTimer);
    reloadTimer = null;
    store.guildId = guildId;
    store.loaded = false;
    store.error = null;
    store.errorCode = null;
    store.soundboard = normalizeSoundboard(null);
    readOnlyRefused = false;
  }

  function entryOf(itemId) {
    return store.soundboard.entries.find((entry) => entry.itemId === itemId) || null;
  }

  function categoryOf(categoryId) {
    return store.soundboard.categories.find((category) => category.id === categoryId) || null;
  }

  // The server's copy of the settings wins over the local guess.
  // Applies the server's copy of a sound; true when it changed what is shown.
  function applyEntryAnswer(itemId, answer) {
    const confirmed = answer && answer.entry;
    const entry = entryOf(itemId);
    if (!confirmed || !entry || confirmed.itemId !== itemId) {
      return false;
    }
    // Every answer brings a new item object: what is shown is compared.
    const shown = () => JSON.stringify([entry.volume, entry.accelerator, entry.item]);
    const before = shown();
    entry.volume = clampVolume(confirmed.volume);
    entry.accelerator = confirmed.accelerator ?? null;
    if (confirmed.item) {
      entry.item = confirmed.item;
    }
    return shown() !== before;
  }

  function applyCategoryAnswer(categoryId, answer) {
    const confirmed = answer && answer.category;
    const category = categoryOf(categoryId);
    if (!confirmed || !category || confirmed.id !== categoryId) {
      return;
    }
    if (typeof confirmed.name === 'string') {
      category.name = confirmed.name;
    }
    category.randomAccelerator = confirmed.randomAccelerator ?? null;
  }

  // `soundboard_check_accelerator`: the shortcut is free on this computer, or
  // the refusal to show. A failed check refuses too.
  async function check(payload) {
    let result = null;
    try {
      result = await command('soundboard_check_accelerator', payload);
    } catch {
      // No answer: the check refuses below.
    }
    const refusal = checkRefusal(result);
    return refusal ? failure('shortcut_conflict', refusal) : null;
  }

  // Writes the order shown (after `before`, the category change of a moved
  // sound). Any refusal re-reads the soundboard: the server's order is the
  // truth to paint again.
  async function saveOrder(guildId, before = async () => {}) {
    // The order of the guild the move was made in, taken now: `before` may
    // still be running when the member opens another guild.
    const body = orderBody(store.soundboard);
    try {
      await before();
      await request(guildId, 'PUT', '/overlay/soundboard/order', body);
      return guildId === store.guildId ? OK : GUILD_LEFT;
    } catch (error) {
      if (guildId === store.guildId) {
        await store.load(guildId);
      }
      throw error;
    }
  }

  // Runs a write with the access rules and turns a refusal into a message.
  async function write(work) {
    const access = store.access();
    if (access !== 'full') {
      const code = access === 'readonly' ? 'read_only_session' : 'member_required';
      return failure(code, ERROR_MESSAGES[code]);
    }
    const guildId = store.guildId;
    if (!guildId || !store.loaded) {
      return failure('not_loaded', 'La soundboard n’est pas encore chargée.');
    }
    try {
      return await work(guildId);
    } catch (error) {
      if (guildId !== store.guildId) {
        return GUILD_LEFT;
      }
      const code = (error && error.code) || null;
      if (code === 'read_only_session') {
        readOnlyRefused = true;
        emit('data');
      }
      return failure(code, errorMessage(error));
    }
  }

  // What a pick (random, next, previous) is made from, for its refusal.
  function pickContext(categoryId) {
    const { entries } = store.soundboard;
    const pool = categoryId ? entries.filter((entry) => entry.categoryId === categoryId) : entries;
    return { pick: true, category: Boolean(categoryId), empty: pool.length === 0 };
  }

  async function run(name, payload, context) {
    try {
      await command(name, payload);
      return OK;
    } catch (error) {
      const code = commandErrorCode(error);
      return failure(code, playErrorMessage(code, context));
    }
  }

  return store;
}
