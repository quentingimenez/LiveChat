// Les pas de seek sont des réglages d'appareil : la board doit retomber sur
// 5/10 lorsque la vue n'est pas encore chargée ou qu'une valeur est invalide,
// et suivre immédiatement une nouvelle vue (sans rechargement).

import assert from 'node:assert/strict';
import test from 'node:test';
import { readFileSync } from 'node:fs';

import {
  currentDeviceSettings,
  seekStepSeconds,
  setDeviceSettings,
} from '../../web/app/core/device-settings.js';

const settingsView = readFileSync(
  new URL('../../web/app/views/settings.js', import.meta.url),
  'utf8',
);

test('sans vue chargée, les pas de seek valent 5 et 10', () => {
  setDeviceSettings(null);
  assert.deepEqual(seekStepSeconds(), { backSec: 5, forwardSec: 10 });
});

test('une vue valide fournit les pas de l’appareil', () => {
  setDeviceSettings({ seekBackSec: 8, seekForwardSec: 20 });
  assert.deepEqual(seekStepSeconds(), { backSec: 8, forwardSec: 20 });
  assert.equal(currentDeviceSettings().seekBackSec, 8);
});

test('une valeur hors bornes ou non entière retombe sur le défaut', () => {
  setDeviceSettings({ seekBackSec: 0, seekForwardSec: 301 });
  assert.deepEqual(seekStepSeconds(), { backSec: 5, forwardSec: 10 });
  setDeviceSettings({ seekBackSec: 5.5, seekForwardSec: '10' });
  assert.deepEqual(seekStepSeconds(), { backSec: 5, forwardSec: 10 });
});

test('les bornes 1 et 300 sont acceptées', () => {
  setDeviceSettings({ seekBackSec: 1, seekForwardSec: 300 });
  assert.deepEqual(seekStepSeconds(), { backSec: 1, forwardSec: 300 });
});

test('la page Paramètres expose les deux pas et les sauvegarde', () => {
  assert.match(settingsView, /'settings-seek-back'/);
  assert.match(settingsView, /'settings-seek-forward'/);
  assert.match(settingsView, /applyPatch\(\{ seekBackSec: value \}\)/);
  assert.match(settingsView, /applyPatch\(\{ seekForwardSec: value \}\)/);
  assert.match(settingsView, /class: 'field settings-number'/);
  assert.match(settingsView, /propres à cet appareil/);
});

