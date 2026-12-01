@echo off
rem Test double of yt-dlp downloading a source that is live: the
rem live_status line printed before the "!is_live" match filter skips it,
rem exit code 0, no file.
echo [lc-media] live_status=is_live
