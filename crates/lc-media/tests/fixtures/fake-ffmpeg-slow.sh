#!/bin/sh
# Test double of ffmpeg slower than the short download timeout of the
# render_budget tests: it takes one second, prints the ebur128 summary a
# montage's mix measurement reads (stderr), and succeeds without writing
# anything.
sleep 1
printf 'Summary:\n\n  Integrated loudness:\n    I:         -30.0 LUFS\n\n  True peak:\n    Peak:       -6.0 dBFS\n' >&2
