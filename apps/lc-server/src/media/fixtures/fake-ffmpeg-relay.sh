#!/bin/sh
# Test double of the relay's ffmpeg, run from a copy in a test folder:
# logs the run and its arguments, writes the fragmented MP4 "stream.mp4" found next to it, then
# waits while a "hold" file is there (a live still running); a "brief" file
# makes it run about a second before it stops. With a "pipe" file it copies
# its standard input instead (a relay fed segment by segment).
dir="$(dirname "$0")"
echo "run $*" >> "$dir/runs.log"
if [ -f "$dir/pipe" ]; then exec cat; fi
cat "$dir/stream.mp4"
if [ -f "$dir/brief" ]; then sleep 1; fi
while [ -f "$dir/hold" ]; do sleep 0.1; done
