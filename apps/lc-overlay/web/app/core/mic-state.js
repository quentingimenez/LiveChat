// The soundboard microphone state the shell reports (`mic_setup_status`),
// shared by the « Micro (soundboard) » settings section and the banner of
// the Soundboard tab: each listens and repaints when it shows.

import { invoke } from './ipc.js';

let view = null;
let loading = false;
// Asked for during a read: the microphones may have changed after it started.
let pending = false;
// Counts the views sent with another answer: a read asked before one of
// them comes back older than it.
let sent = 0;
const listeners = new Set();

// What an answer that cannot be read stands for: once read, the view is
// never null again, so nothing asks for it in a loop.
const UNREADABLE = Object.freeze({ available: false, unavailableReason: 'status_failed', devices: [] });

function changed() {
  for (const listener of [...listeners]) {
    listener(view);
  }
}

// The last view, or null until the first one arrives.
export function micView() {
  return view;
}

export function micViewLoading() {
  return loading;
}

// A view the shell sent with another answer (`mic_setup_run`).
export function setMicView(next) {
  sent += 1;
  view = next;
  changed();
}

export function onMicView(listener) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

// Reads the view again; one read at a time. Asked for during a read, it
// reads once more when that read ends, however many times it was asked
// meanwhile. A view sent meanwhile (a run's answer) is newer than a read
// asked before it, which is then dropped.
export async function loadMicView() {
  if (loading) {
    pending = true;
    return;
  }
  loading = true;
  const asked = sent;
  let next = UNREADABLE;
  try {
    const answer = await invoke('mic_setup_status');
    next = answer && typeof answer === 'object' ? answer : UNREADABLE;
  } catch (error) {
    console.warn('État du micro illisible :', error);
  } finally {
    loading = false;
  }
  if (asked === sent) {
    view = next;
  }
  const again = pending;
  pending = false;
  changed();
  if (again) {
    await loadMicView();
  }
}
