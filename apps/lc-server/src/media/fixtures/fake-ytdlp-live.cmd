@echo off
rem Test double of a yt-dlp live probe, run from a copy in a test folder:
rem logs the probe; an "offline" file next to it means the live is over, a
rem "broken" file a failed probe, else it prints "probe.json" (a running live).
echo probe>> "%~dp0probes.log"
if exist "%~dp0offline" goto offline
if exist "%~dp0broken" goto broken
type "%~dp0probe.json"
exit /b 0
:offline
echo ERROR: [twitch:stream] somechannel: The channel is not currently live 1>&2
exit /b 1
:broken
echo ERROR: Unable to download webpage: network unreachable 1>&2
exit /b 1
