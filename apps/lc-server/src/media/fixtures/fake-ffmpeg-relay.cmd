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
rem The copy, as it comes, is made by the test binary that set
rem LC_FAKE_FFMPEG_COPIER (fake_tools in live.rs): no stock command copies
rem binary input as it comes, and PowerShell took seconds to start on a loaded
rem machine. Its copy comes out on standard error, sent here to standard
rem output; libtest's own lines go to nul.
set LC_FAKE_FFMPEG_COPY=1
%LC_FAKE_FFMPEG_COPIER% 2>&1 1>nul
