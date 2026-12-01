@echo off
rem Test double of the relay's ffmpeg, run from a copy in a test folder:
rem logs the run and its arguments, writes the fragmented MP4 "stream.mp4" found next to it, then
rem waits while a "hold" file is there (a live still running); a "brief" file
rem makes it run about a second before it stops. With a "pipe" file it copies
rem its standard input instead (a relay fed segment by segment).
echo run %*>> "%~dp0runs.log"
if exist "%~dp0pipe" goto pipe
type "%~dp0stream.mp4"
if exist "%~dp0brief" ping -n 2 127.0.0.1 > nul
:hold
if not exist "%~dp0hold" exit /b 0
ping -n 2 127.0.0.1 > nul
goto hold
:pipe
powershell -NoProfile -NonInteractive -Command "[Console]::OpenStandardInput().CopyTo([Console]::OpenStandardOutput())"
