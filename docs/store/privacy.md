# Privacy policy — LiveChat extension

**English** · [Français](privacy.fr.md)

Last updated: November 21, 2026.

This policy describes how data is processed by the "LiveChat Extension" browser extension,
published for Chromium (Chrome, Edge, Brave) and for Firefox (`livechat-extension@livechat`,
addons.mozilla.org listing to come). The extension has no server of its own: it sends the media
you choose to **your** LiveChat instance, which you operate.

## Data processed

| Data | Where it goes | Why |
| --- | --- | --- |
| Settings (server URL, ingestion token, guild identifier, author name and avatar) | Your browser's `browser.storage.local` only | To know where to send media, and to sign what is sent |
| URL of the post, text and display duration of a media item | The server you configured, through `POST /ingest` | To add the media to the board and the overlay |
| Direct URL of the media file detected on TikTok | In memory in the tab, never saved | To get the file sent by the site rather than downloading it again |

The data declared in the Firefox manifest are: `browsingActivity` (the URL of the page you send)
and `authenticationInfo` (the LiveChat pairing token). No data is collected outside these
categories.

None of this is sent to the extension's publisher, to Mozilla, to Google or to any other third
party. The extension uses no analytics, no advertising and no remote code. Permission to access
your server is requested at run time, after you type its URL in the options.

## Retention

The settings stay in your browser until they are changed, the extension is uninstalled or its data
is deleted. The media you send are kept by your LiveChat server, according to its configuration
(board, cache, history).

## Your rights

You can view and delete the settings at any time: uninstall the extension, or clear its data from
the browser's extensions page (`chrome://extensions` or `about:addons`). The data sent to your
server can be deleted from that server (board, history) or by contacting its operator.

## Contact

Quentingimenez — <https://github.com/quentingimenez/LiveChat/issues>.

## Changes

Any change to this policy will be published in this file, with the update date above.
