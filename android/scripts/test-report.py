"""Prints the totals and the failures of the JUnit XML reports of the Gradle build.

Usage, from the repository root: python3 android/scripts/test-report.py
"""

import glob
import re
import sys

totals = {"tests": 0, "skipped": 0, "failures": 0, "errors": 0}
reports = glob.glob("android/*/build/test-results/**/*.xml", recursive=True)
for path in reports:
    text = open(path, encoding="utf-8").read()
    suite = re.search(r"<testsuite [^>]*>", text)
    if not suite:
        continue
    for key in totals:
        value = re.search(rf' {key}="(\d+)"', suite.group(0))
        totals[key] += int(value.group(1)) if value else 0
    for name, cls, kind, message in re.findall(
        r'<testcase name="([^"]*)" classname="([^"]*)"[^>]*>\s*<(failure|error) message="([^"]{0,500})', text
    ):
        print(f"{kind.upper()} {cls.split('.')[-1]} | {name} | {message}")

print(f"{len(reports)} report(s):", " ".join(f"{key}={value}" for key, value in totals.items()))
sys.exit(1 if totals["failures"] or totals["errors"] or not reports else 0)
