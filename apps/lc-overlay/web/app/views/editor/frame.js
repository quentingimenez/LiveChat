// Full-window frame shared by the image editor and the audio/video editor:
// title bar, undo/redo, stage, side panel, optional timeline, save actions.

import { h, icon, registerIcons, resetOnDoubleClick } from '../../core/dom.js';
import { bindRangeFill } from '../../core/range-fill.js';
import { createTitleField } from './title-field.js';

registerIcons({
  undo: 'M8 8L4 12l4 4M4 12h10a5 5 0 010 10h-2',
  redo: 'M16 8l4 4-4 4M20 12H10a5 5 0 000 10h2',
  rotateLeft: 'M4 5v5h5M4.6 10A8 8 0 1112 20',
  rotateRight: 'M20 5v5h-5M19.4 10A8 8 0 1012 20',
  flipH: 'M12 3v18M8 7l-5 5 5 5zM16 7l5 5-5 5z',
  flipV: 'M3 12h18M7 8l5-5 5 5zM7 16l5 5 5-5z',
  crop: 'M7 3v14h14M3 7h14v14',
  edit: 'M4 20l4-1L19 8l-3-3L5 16zM14 7l3 3',
  speed: 'M4 18a8 8 0 1116 0M12 18l3.5-4.5',
});
registerIcons({ pause: 'M7 5h3.5v14H7zM13.5 5H17v14h-3.5z' }, { filled: true });

function isTyping(target) {
  if (!(target instanceof HTMLElement)) {
    return false;
  }
  if (target.tagName === 'TEXTAREA' || target.tagName === 'SELECT') {
    return true;
  }
  if (target.tagName !== 'INPUT') {
    return false;
  }
  return !['range', 'checkbox', 'color', 'button'].includes(target.type);
}

// Opens the frame. `title` names the media, `titleValue` is its own title (the
// empty string when the board derives one from the source) and `rename`, when
// given, saves a new title from the bar. Returns the frame's slots and
// controls; the editor fills them once its media is loaded.
export function openEditorFrame({ title, titleValue = '', rename = null }) {
  const root = document.getElementById('dialog-root');
  let editor = null; // { onKey(event, typing) -> handled, isDirty(), undo(), redo(), canUndo(), canRedo(), destroy(), closeLayers()? }
  let closed = false;
  // A busy message covers the editor: work is being saved or sent.
  let busy = false;
  // Called once when the frame closes, before any editor is built (a media
  // still being imported keeps the frame waiting).
  const closeHandlers = new Set();

  const titleField = createTitleField({ title, value: titleValue, rename });

  const undoButton = h('button', { class: 'btn is-quiet icon-btn', type: 'button', title: 'Annuler (Ctrl+Z)', 'aria-label': 'Annuler la dernière action', disabled: true, onClick: () => editor && editor.undo() }, icon('undo'));
  const redoButton = h('button', { class: 'btn is-quiet icon-btn', type: 'button', title: 'Rétablir (Ctrl+Y)', 'aria-label': 'Rétablir', disabled: true, onClick: () => editor && editor.redo() }, icon('redo'));
  const status = h('span', { class: 'editor-status', 'aria-live': 'polite' });
  const actions = h('div', { class: 'editor-actions' });
  const extra = h('div', { class: 'editor-bar-extra', hidden: true });
  const stage = h('div', { class: 'editor-stage' }, h('p', { class: 'editor-loading' }, 'Chargement du média…'));
  const rail = h('div', { class: 'editor-rail', role: 'toolbar', 'aria-orientation': 'vertical', 'aria-label': 'Outils', hidden: true });
  const panel = h('aside', { class: 'editor-panel', hidden: true });
  const timeline = h('footer', { class: 'editor-timeline', hidden: true });
  const veil = h('div', { class: 'editor-veil', hidden: true });

  const node = h(
    'div',
    { class: 'editor', role: 'dialog', 'aria-modal': 'true', 'aria-label': `Éditeur\u00A0: ${title}`, tabindex: '-1' },
    h(
      'header',
      { class: 'editor-bar' },
      h(
        'div',
        { class: 'editor-bar-lead' },
        h('button', { class: 'btn is-quiet icon-btn', type: 'button', 'aria-label': 'Fermer l’éditeur', title: 'Fermer l’éditeur (Échap)', onClick: requestClose }, icon('close')),
        titleField.node,
      ),
      h('div', { class: 'editor-history', role: 'group', 'aria-label': 'Historique des modifications' }, undoButton, redoButton),
      h('div', { class: 'editor-bar-trail' }, extra, status, actions),
    ),
    h('div', { class: 'editor-body' }, rail, stage, panel),
    timeline,
    veil,
  );

  function close() {
    if (closed) {
      return;
    }
    closed = true;
    document.removeEventListener('keydown', onKeydown, true);
    if (editor && editor.destroy) {
      editor.destroy();
    }
    for (const handler of [...closeHandlers]) {
      handler();
    }
    closeHandlers.clear();
    // Only the editor leaves: a dialog under it (« Ajouter un média ») stays.
    node.remove();
  }

  // Covers the editor with the veil. What the editor opened over itself (the
  // timeline's menu, the board list) closes first: the veil is on top.
  function cover(content) {
    if (editor && editor.closeLayers) {
      editor.closeLayers();
    }
    veil.replaceChildren(content);
    veil.hidden = false;
  }

  // Shows one dialog over the editor. The first button takes the focus; Échap
  // closes the veil without running anything.
  function showVeil(content) {
    cover(content);
    const target = veil.querySelector('button');
    (target || node).focus();
  }

  function hideVeil() {
    veil.hidden = true;
    node.focus();
  }

  // Asks before a destructive action. `action` runs only once confirmed.
  function askConfirm({ title, text, confirmLabel, cancelLabel = 'Annuler' }, action) {
    showVeil(
      h(
        'div',
        { class: 'editor-confirm', role: 'alertdialog', 'aria-label': title },
        h('h3', null, title),
        h('p', null, text),
        h(
          'div',
          { class: 'actions' },
          h('button', { class: 'btn is-quiet', type: 'button', onClick: hideVeil }, cancelLabel),
          h('button', { class: 'btn is-danger', type: 'button', onClick: () => { hideVeil(); action(); } }, confirmLabel),
        ),
      ),
    );
  }

  // Leaving with unsaved work asks first.
  function requestClose() {
    if (!editor || !editor.isDirty()) {
      close();
      return;
    }
    showVeil(
      h(
        'div',
        { class: 'editor-confirm', role: 'alertdialog', 'aria-label': 'Abandonner les modifications' },
        h('h3', null, 'Abandonner les modifications\u00A0?'),
        h('p', null, 'Ce que tu as fait dans l’éditeur ne sera pas enregistré.'),
        h(
          'div',
          { class: 'actions' },
          h('button', { class: 'btn is-quiet', type: 'button', onClick: hideVeil }, 'Continuer l’édition'),
          h('button', { class: 'btn is-danger', type: 'button', onClick: close }, 'Abandonner'),
        ),
      ),
    );
  }

  // Keys are handled here, before the board's own shortcuts (drawer, capture).
  function onKeydown(event) {
    if (closed) {
      return;
    }
    event.stopPropagation();
    if (!veil.hidden) {
      // A busy message holds every key until its work is done: nothing under
      // it may change what is being saved. A dialog closes on Escape.
      if (busy) {
        event.preventDefault();
      } else if (event.key === 'Escape') {
        event.preventDefault();
        hideVeil();
      }
      return;
    }
    const typing = isTyping(event.target);
    // The title field is inside the frame, whose key handler runs first: Enter
    // and Escape are routed to it instead of the editor.
    if (typing && titleField.owns(event.target)) {
      if (event.key === 'Enter' && !event.isComposing) {
        event.preventDefault();
        titleField.commit();
        titleField.focus();
        return;
      }
      if (event.key === 'Escape') {
        event.preventDefault();
        titleField.cancel();
        titleField.focus();
        return;
      }
    }
    const mod = event.ctrlKey || event.metaKey;
    if (mod && !event.altKey && event.key.toLowerCase() === 'z' && !typing) {
      event.preventDefault();
      if (editor) {
        (event.shiftKey ? editor.redo : editor.undo)();
      }
      return;
    }
    if (mod && !event.altKey && event.key.toLowerCase() === 'y' && !typing) {
      event.preventDefault();
      if (editor) {
        editor.redo();
      }
      return;
    }
    if (editor && editor.onKey && editor.onKey(event, typing)) {
      event.preventDefault();
      return;
    }
    if (event.key === 'Escape') {
      event.preventDefault();
      if (typing) {
        event.target.blur();
        node.focus();
      } else {
        requestClose();
      }
    }
  }

  document.addEventListener('keydown', onKeydown, true);
  root.append(node);
  node.focus();

  const frame = {
    node,
    stage,
    rail,
    panel,
    timeline,
    close,
    requestClose,
    isClosed: () => closed,
    // `handler()` runs when the frame closes. Returns the unsubscribe.
    onClose(handler) {
      closeHandlers.add(handler);
      return () => closeHandlers.delete(handler);
    },
    setEditor(next) {
      editor = next;
      frame.refreshHistory();
    },
    // Enables undo/redo from the editor's history.
    refreshHistory() {
      undoButton.disabled = !editor || !editor.canUndo();
      redoButton.disabled = !editor || !editor.canRedo();
    },
    setStatus(text) {
      status.textContent = text || '';
    },
    // A compact control group in the top bar, before the status. The export
    // format of the audio/video editor lives there, out of the tool panels.
    setExtra(content) {
      extra.replaceChildren(...(content ? [content] : []));
      extra.hidden = !content;
    },
    // `buttons`: [{ label, title, primary, danger, disabled, onClick }]. A
    // secondary action is quiet; a danger one stays red on hover.
    setActions(buttons) {
      actions.replaceChildren(
        ...(buttons || []).map((button) =>
          h(
            'button',
            {
              class: `btn${button.primary ? ' is-primary' : ' is-quiet'}${button.danger ? ' is-danger' : ''}`,
              type: 'button',
              title: button.title || null,
              disabled: Boolean(button.disabled),
              onClick: button.onClick,
            },
            button.label,
          ),
        ),
      );
    },
    // A blocking message over the whole editor while work is saved or sent.
    // Only `setBusy(null)` (or closing) takes it away.
    setBusy(text) {
      busy = Boolean(text);
      if (!text) {
        veil.hidden = true;
        return;
      }
      cover(h('div', { class: 'editor-confirm' }, h('p', null, text)));
    },
    // A confirmation over the editor; `action` runs only once confirmed.
    confirm: askConfirm,
    // What the stage says while the editor is not built yet.
    showWaiting(text) {
      stage.replaceChildren(h('p', { class: 'editor-loading', role: 'status' }, text));
    },
    showError(text, heading = 'Média illisible') {
      stage.replaceChildren(h('div', { class: 'empty' }, h('h2', null, heading), h('p', null, text)));
      frame.setActions([]);
    },
  };
  frame.setActions([]);
  return frame;
}

// Small building blocks of the side panels.
export function section(title, ...children) {
  return h('section', { class: 'editor-section' }, title ? h('h3', null, title) : null, ...children);
}

// Read-only facts about the media (dimensions, duration), aligned in the panel.
export function facts(entries) {
  return h(
    'dl',
    { class: 'editor-facts' },
    entries.filter(Boolean).map(([label, value]) => h('div', null, h('dt', null, label), h('dd', null, value))),
  );
}

// A row of exclusive choices. `options`: [[value, label, iconName?]].
// `className` adds a layout modifier (`is-grid-2`, `is-grid-3`).
export function choices(options, current, onPick, label, className = '') {
  return h(
    'div',
    { class: `editor-choices${className ? ` ${className}` : ''}`, role: 'group', 'aria-label': label || null },
    options.map(([value, text, glyph]) =>
      h(
        'button',
        { class: `chip${value === current ? ' is-active' : ''}`, type: 'button', 'aria-pressed': String(value === current), onClick: () => onPick(value) },
        glyph ? icon(glyph) : null,
        text,
      ),
    ),
  );
}

// A labelled slider. `onInput` follows the thumb, `onCommit` fires when it
// is released; `format` renders the value shown next to the label. A double
// click puts the slider back to `defaultValue`.
export function slider({ label, min, max, step, value, format, onInput, onCommit, defaultValue }) {
  const output = h('span', { class: 'editor-value' }, format ? format(value) : String(value));
  const input = h('input', {
    type: 'range',
    min: String(min),
    max: String(max),
    step: String(step || 1),
    value: String(value),
    onInput: () => {
      const next = Number(input.value);
      output.textContent = format ? format(next) : String(next);
      onInput(next);
    },
    onChange: () => {
      if (onCommit) {
        onCommit(Number(input.value));
      }
    },
  });
  bindRangeFill(input);
  resetOnDoubleClick(input, defaultValue);
  return h('label', { class: 'editor-slider' }, h('span', { class: 'editor-slider-head' }, label, output), input);
}

export function toggle(label, checked, onChange) {
  const input = h('input', { type: 'checkbox', checked, onChange: () => onChange(input.checked) });
  return h('label', { class: 'switch' }, input, label);
}
