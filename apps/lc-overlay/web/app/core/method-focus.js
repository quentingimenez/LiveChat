// « Ajouter un appareil »: a method that has produced its code stays alone on
// screen. The caller builds the method cards and the back control; these
// helpers only move their `hidden` state, so the rule is testable without a DOM.

// Shows `card` alone among `cards` and reveals `back`. A card that is not in
// the list changes nothing: hiding every method would leave an empty panel.
export function showOnlyMethod(cards, back, card) {
  if (!cards.includes(card)) {
    return;
  }
  cards.forEach((other) => {
    other.hidden = other !== card;
  });
  back.hidden = false;
}

// Back to the full list of methods.
export function showAllMethods(cards, back) {
  cards.forEach((card) => {
    card.hidden = false;
  });
  back.hidden = true;
}

// Runs `make`, which resolves to true once the method shows its code, then
// isolates the method and brings it into view. A refused creation leaves the
// list as it was: an isolated card with nothing in it would be a dead end.
export async function openMethod(cards, back, card, make) {
  if ((await make()) !== true) {
    return;
  }
  showOnlyMethod(cards, back, card);
  card.scrollIntoView({ block: 'nearest' });
}
