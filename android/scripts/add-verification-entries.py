#!/usr/bin/env python3
"""Adds to gradle/verification-metadata.xml the files Gradle refused.

`./gradlew --write-verification-metadata sha256 <tasks>` does not record some
BOM and parent POM files of the build plugins; a build from an empty cache then
fails with "Dependency verification failed" and lists them. This script reads
that list from a Gradle log, downloads each file from the repositories of
settings.gradle.kts and records its checksum.

Usage, from android/:
    ./gradlew --console=plain verify > /tmp/gradle.log 2>&1
    python3 scripts/add-verification-entries.py /tmp/gradle.log

Exit code 0 when entries were added (run the build again), 3 when the log
lists nothing to add. Review the diff: every added file becomes trusted.
"""
import hashlib
import pathlib
import re
import sys
import urllib.error
import urllib.request

REPOSITORIES = [
    "https://dl.google.com/dl/android/maven2",
    "https://repo.maven.apache.org/maven2",
    "https://plugins.gradle.org/m2",
]
FAILED = re.compile(r"^\s+- (?P<file>\S+) \((?P<group>[^:\s]+):(?P<name>[^:\s]+):(?P<version>[^)\s]+)\) from repository")
SAFE = re.compile(r"^[A-Za-z0-9._+-]+$")
ORIGIN = "Added by scripts/add-verification-entries.py: not recorded by Gradle"


def download(group, name, version, file):
    for repository in REPOSITORIES:
        url = f"{repository}/{group.replace('.', '/')}/{name}/{version}/{file}"
        try:
            with urllib.request.urlopen(url, timeout=30) as response:
                return response.read()
        except urllib.error.HTTPError as error:
            if error.code != 404:
                raise
    raise SystemExit(f"{group}:{name}:{version}/{file} is in none of the repositories")


def main():
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    metadata_path = pathlib.Path(__file__).resolve().parent.parent / "gradle" / "verification-metadata.xml"
    metadata = metadata_path.read_text(encoding="utf-8")
    log = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8", errors="replace")
    entries = sorted({match.group("group", "name", "version", "file") for match in map(FAILED.match, log.splitlines()) if match})
    if not entries:
        print("nothing to add: the log lists no refused file")
        return 3
    for group, name, version, file in entries:
        if not all(SAFE.match(part) for part in (group, name, version, file)):
            raise SystemExit(f"unexpected characters in {group}:{name}:{version}/{file}")
        digest = hashlib.sha256(download(group, name, version, file)).hexdigest()
        artifact = f'         <artifact name="{file}">\n            <sha256 value="{digest}" origin="{ORIGIN}"/>\n         </artifact>\n'
        opening = f'      <component group="{group}" name="{name}" version="{version}">\n'
        if opening in metadata:
            component = metadata.split(opening, 1)[1].split("</component>", 1)[0]
            if f'<artifact name="{file}">' in component:
                raise SystemExit(f"{file} is already recorded with another checksum: it changed upstream, do not trust it blindly")
            metadata = metadata.replace(opening, opening + artifact, 1)
        else:
            metadata = metadata.replace("   </components>", f"{opening}{artifact}      </component>\n   </components>", 1)
        print(f"added {group}:{name}:{version}/{file} sha256={digest}")
    metadata_path.write_text(metadata, encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
