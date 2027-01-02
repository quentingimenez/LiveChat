# LiveChat brand guidelines

LiveChat's visual reference: logo, colors, typography and icons. It applies to the overlay's
board, to the icons (tray, installer, windows) and to the browser extension. The administration
panel, to be redone later, will have to follow it.

Out of scope: the rendering of media on the stream's screen (overlay window) and the bot's Discord
embeds do not change.

## The logo

Three framing corners stand for the stream's screen. The fourth, at the top right, is replaced by
an amber bubble that launches media: a message that appears on top of what you are watching.

It exists in two drawings, on a 256 × 256 grid:

| Drawing | Use | Corners | Bubble |
| --- | --- | --- | --- |
| Full | 48 px and up | stroke of 18 | 116 × 96, radius 28 |
| Simplified | 32 px and below | stroke of 28 | 138 × 114, radius 32 |

The simplified drawing thickens the strokes and the bubble to stay readable at 16 px. Do not scale
the full drawing below 48 px.

### Logo colors

- Bubble: Amber `#F2B544`. Play triangle: Amber ink `#2A1D02`.
- Corners: the text color of the background, Chalk `#E9EBF3` on a dark background, Slate `#171B25`
  on a light one.
- The bubble stays amber on every background. It is never placed on an amber or yellow background.

### Application icon

For the executable, the installer, the windows and the extension, the logo sits on a Slate
`#171B25` tile with rounded corners (radius 56 out of 256), to stay readable on a light or dark
taskbar or toolbar. Inner margin: 36 units for the full drawing, 22 for the simplified one.

The same drawing exists on three backgrounds:

| Variant | Background | Corners | Use |
| --- | --- | --- | --- |
| `livechat-app-icon.svg` | Slate tile `#171B25` | Chalk `#E9EBF3` | executable, installer, windows, toolbar (default) |
| `livechat-app-icon-light.svg` | light tile `#EEF1F7` | Slate `#171B25` | light media: store, documentation, visuals |
| `livechat-app-icon-transparent.svg` | none | Slate `#171B25` | media that already provide their own background |

The Slate tile remains the default for the files we ship: it is the one that works on both a light
and a dark taskbar. The light variant and the one without a background are only for media that
impose a light surface; in that case the corners turn to Slate, as for the logo.

The tray icon has no tile: it follows the theme of the Windows taskbar (Chalk corners on a dark bar,
Slate on a light one).

### Clear space and minimum size

- Leave free space around the logo of at least 1/8 of its size (32 units on the 256 grid).
- Minimum size: 16 px, with the simplified drawing.

### To avoid

- Coloring the corners amber, or the bubble any other color.
- Rotating, distorting, adding a shadow, an outline or a gradient.
- Moving the bubble or restoring the fourth corner.
- Using the full drawing below 48 px.

## Colors

The palette is the board's (CSS tokens of `apps/lc-overlay/web/app/styles/base.css`). Bluish slate
for surfaces; amber is reserved for what goes on screen: when something is amber, it is going on
screen (current playback, Play button, logo bubble).

The table below gives the values of the dark theme, the default one; the light theme only changes
the value of the tokens (see "Themes"). The French names used in the code comments are in
parentheses.

| Name | Token | Value | Role |
| --- | --- | --- | --- |
| Slate (Ardoise) | `--slate-900` | `#171B25` | main background, icon tile |
| Slate 800 (Ardoise 800) | `--slate-800` | `#1E2330` | background of the content area |
| Control room (Régie) | `--slate-700` | `#262C3C` | surfaces, buttons, notifications |
| Light control room (Régie claire) | `--slate-600` | `#30384C` | hover, badges |
| Line (Trait) | `--line` | `#3A4259` | borders, separators |
| Chalk (Craie) | `--text` | `#E9EBF3` | text, logo corners on a dark background |
| Soft text (Texte doux) | `--text-soft` | `#A3ABC2` | secondary text |
| Faint text (Texte discret) | `--text-faint` | `#717A93` | hints, placeholders |
| Amber (Ambre) | `--amber` | `#F2B544` | on screen: playback, Play, bubble |
| Amber ink (Encre ambre) | `--amber-ink` | `#2A1D02` | text and pictograms placed on amber |
| Red (Rouge) | `--red` | `#EC6A70` | errors, destructive actions |
| Green (Vert) | `--green` | `#5FC9A3` | success |
| Blue (Bleu) | `--blue` | `#7FA8F5` | focus, information, links |

Contrast to respect: body text in Chalk or Soft text on Slate; on amber, Amber ink only.

## Themes

The interface exists in two themes, dark and light. Dark remains the default; light is chosen in
Paramètres → Apparence (Settings → Appearance, board) and in the extension's options page. The third
choice, "Système" (system), follows the light/dark theme of Windows (board) or of the browser
(extension).

Both themes share the same guidelines: only the tokens change value, the components have no rule of
their own. On the board, the light theme is carried by
`apps/lc-overlay/web/app/styles/theme-light.css` on `<html data-theme="light">`; in the extension, by
`extension/src/styles/theme-light.css` on `<html data-lce-theme="light">`.

| Name | Token | Light value | Role |
| --- | --- | --- | --- |
| Surface | `--slate-900` | `#EEF1F7` | main background |
| Light surface (Surface claire) | `--slate-800` | `#FFFFFF` | content area, cards |
| Control room (Régie) | `--slate-700` | `#F1F4FA` | buttons, notifications |
| Light control room (Régie claire) | `--slate-600` | `#E3E9F3` | hover, badges |
| Line (Trait) | `--line` | `#D5DCE8` | borders, separators |
| Slate (Ardoise) | `--text` | `#171B25` | text, logo corners on a light background |
| Soft text (Texte doux) | `--text-soft` | `#4F5972` | secondary text |
| Faint text (Texte discret) | `--text-faint` | `#6F7A90` | hints, placeholders |

Amber does not change: it stays reserved for what goes on screen, and only Amber ink is written on
amber. On a light surface, the accents that carried text take their dark variant (`--amber-text`,
`--red-text`, `--green-text`, `--blue-text`) to keep the contrast; fills and strokes keep the vivid
color of the guidelines.

The logo's corners follow the surface: `logo.svg` (Chalk) on the dark board, `logo-light.svg` (Slate)
on the light board.

Two surfaces stay dark in both themes, because they show what goes on screen: the overlay's media
window and the card that identifies the displays. The widgets injected into pages (buttons, toasts,
modals) follow the extension's theme. The send button carries the simplified drawing with
`currentColor` corners: it borrows the text color of the host page (Chalk on a dark YouTube, Slate on
a light YouTube) and keeps the amber bubble on TikTok's dark badge as well as on a light X.

## Typography

Windows system font, no web font (the board works offline under a strict CSP):

```css
font-family: 'Segoe UI Variable Text', 'Segoe UI', system-ui, sans-serif;
```

- Text: 14 px, line height 1.45.
- Section titles: 17 px, weight 600.
- Pairing code and technical values: `'Cascadia Mono', Consolas, monospace`.

Labels are in French, in sentence case ("Ouvrir la board", not "Ouvrir La Board"), without decorative
capitals. A button says what it does; the message that follows uses the same verb.

## Layout and writing

Components no longer pick their margins or sizes case by case: `base.css` carries the tokens, and the
feature stylesheets use them.

- Spacing: `--space-1` to `--space-8` (4, 8, 12, 16, 20, 24, 32, 40 px). Screens are composed with
  these steps, not with made-up values.
- Text: `--text-xs` to `--text-xl` (12, 13, 14, 17, 20 px); line height `--leading-tight` (1.25) for
  titles, `--leading-base` (1.45) for body text.
- Line length: `--measure` (62 characters) for descriptions and help texts. A sentence that fits on a
  single line in the available width stays on it, even beyond 62 characters; otherwise the
  62-character cap comes back (on resize too). Beyond that, the eye loses the start of the next line.
- Line breaks: `text-wrap: balance` on titles, `text-wrap: pretty` on paragraphs, non-breaking spaces
  before `: ; ! ?` (French typography) and between a number and its unit. No `text-align: justify`: at
  62 characters, justification creates rivers.
- Card titles: two lines maximum (`-webkit-line-clamp: 2`), cut at the end of a word; the full title
  stays in the tooltip and the detail drawer. The reserved height is the one computed by
  `masonry.js`: the two must stay in agreement.
- A single primary button (`is-primary`, blue) per screen or dialog. Amber stays reserved for what
  goes on air; a form never has amber.
- Targets at least 32 px high; icons alone always come with an `aria-label` and a tooltip.
- Dialogs: fixed header and footer, only the body scrolls, close button at the top right, main action
  visible without scrolling.
- Writing: sentence case, informal "tu", one term per concept ("média", "légende", "appareil",
  "écran": media, caption, device, screen). A button says what it does; the message that follows uses
  the same verb.

## Files

Sources (in `logo/`):

| File | Content |
| --- | --- |
| `livechat-logo-on-dark.svg` | full drawing, Chalk corners |
| `livechat-logo-on-light.svg` | full drawing, Slate corners |
| `livechat-logo-small-on-dark.svg` | simplified drawing, Chalk corners |
| `livechat-logo-small-on-light.svg` | simplified drawing, Slate corners |
| `livechat-logo-current-color.svg` | full drawing, `currentColor` corners (to embed in a page) |
| `livechat-app-icon.svg` | tile + full drawing |
| `livechat-app-icon-small.svg` | tile + simplified drawing |
| `livechat-app-icon-light.svg` | light tile + full drawing |
| `livechat-app-icon-transparent.svg` | full drawing without a background |

The send button injected by the extension embeds none of these files: an SVG placed in a host page
would require `web_accessible_resources` and a network request.
`extension/src/content/brand-logo.ts` reproduces the simplified drawing as markup, with
`currentColor` corners (the button is at least 16 px).

Generated icons:

| File | Content | Use |
| --- | --- | --- |
| `apps/lc-overlay/icons/icon.ico` | tile, 16, 24, 32 (simplified), 48, 64, 128, 256 | executable, installer, windows |
| `apps/lc-overlay/icons/icon.png` | tile, 512 | icon of the Tauri bundle |
| `apps/lc-overlay/icons/tray-dark.png` | simplified, Chalk corners, 32 | tray, dark taskbar |
| `apps/lc-overlay/icons/tray-light.png` | simplified, Slate corners, 32 | tray, light taskbar |
| `extension/public/icons/icon-16.png` … `icon-32.png` | tile, simplified | browser toolbar |
| `extension/public/icons/icon-48.png`, `icon-128.png` | tile, full | extensions page, store |
| `docs/brand/png/app-icon-light-128.png`, `-512.png` | light tile, full | store, documentation |
| `docs/brand/png/app-icon-transparent-128.png`, `-512.png` | no background, Slate corners | store, documentation |

To regenerate the icons after changing the SVGs (Windows, with Microsoft Edge and Pillow), from
PowerShell at the repository root:

```powershell
python docs/brand/render_icons.py
```

To check that every shipped icon is present, at the right size and with the expected background
(Slate tile, light tile or transparency), without writing anything:

```powershell
python docs/brand/render_icons.py --check
```
