@echo off
rem Test double of yt-dlp on a running live: a probe (--dump-single-json)
rem prints the JSON of the live, a download says it skipped a live.
echo %* | findstr /c:"--dump-single-json" > nul
if errorlevel 1 goto download
type "%~dp0live_probe_online.json"
exit /b 0
:download
echo [lc-media] live_status=is_live
