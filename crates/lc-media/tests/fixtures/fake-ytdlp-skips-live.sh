#!/bin/sh
# Test double of yt-dlp downloading a source that is live: the
# live_status line printed before the "!is_live" match filter skips it,
# exit code 0, no file.
echo "[lc-media] live_status=is_live"
