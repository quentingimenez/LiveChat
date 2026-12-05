"""Prints the totals and the surviving mutants of the PIT report of android/core.

Usage, from the repository root: python3 android/scripts/pitest-report.py

Exit code 1 when a mutant survives without a justification below. A new
survivor is killed by a test, or added here with the reason it cannot be.
"""

import collections
import sys
import xml.etree.ElementTree as ET

# Mutants of code the Kotlin compiler adds, with no behaviour of ours to test.
GENERATED = {
    "kotlin/jvm/internal/Intrinsics::": "null check added by the compiler on a platform type",
    "kotlin/io/CloseableKt::closeFinally": "closing a stream after use: nothing observable in a test",
}

# (source file, method, text of the description) -> why no test can kill it.
JUSTIFIED = {
    ("IngestClient.kt", "open", "HttpURLConnection::setRequestMethod"): (
        "equivalent: the JDK already sends POST once a body is written and GET otherwise"
    ),
    ("IngestClient.kt", "open", "HttpURLConnection::setConnectTimeout"): (
        "only shows against a host that never answers the connection; tests use the loopback address only"
    ),
    ("IngestClient.kt", "sendFile", "HttpURLConnection::setFixedLengthStreamingMode"): (
        "same bytes on the wire; without it the JDK buffers the file in memory, which a test would need gigabytes to see"
    ),
    ("IngestClient.kt", "read", "HttpURLConnection::disconnect"): "releasing the connection: nothing observable in a test",
}


def reason(mutation):
    description = mutation.findtext("description") or ""
    for marker, why in GENERATED.items():
        if marker in description:
            return why
    key_file, key_method = mutation.findtext("sourceFile"), mutation.findtext("mutatedMethod")
    for (source, method, marker), why in JUSTIFIED.items():
        if source == key_file and method == key_method and marker in description:
            return why
    return None


root = ET.parse("android/core/build/reports/pitest/mutations.xml").getroot()
status = collections.Counter()
justified = collections.Counter()
for mutation in root.iter("mutation"):
    state = mutation.get("status")
    if state in ("KILLED", "TIMED_OUT"):
        status[state] += 1
        continue
    why = reason(mutation)
    if why:
        justified[why] += 1
        continue
    status[state] += 1
    print(
        state,
        f"{mutation.findtext('sourceFile')}:{mutation.findtext('lineNumber')}",
        mutation.findtext("mutatedMethod"),
        "|",
        mutation.findtext("description"),
    )
for why, count in sorted(justified.items()):
    print(f"JUSTIFIED x{count}: {why}")
print(" ".join(f"{key}={value}" for key, value in sorted(status.items())), f"JUSTIFIED={sum(justified.values())}")
sys.exit(0 if set(status) <= {"KILLED", "TIMED_OUT"} else 1)
