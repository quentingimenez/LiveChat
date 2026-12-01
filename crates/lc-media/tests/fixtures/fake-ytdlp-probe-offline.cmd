@echo off
rem Test double of a yt-dlp live probe on an offline channel.
echo ERROR: [twitch:stream] somechannel: The channel is not currently live 1>&2
exit /b 1
