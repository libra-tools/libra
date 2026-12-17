#!/usr/bin/env python3
"""Run a test command and fail if it changes the checkout's SQLite schema."""

import argparse
from contextlib import closing
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile


def repository_database(checkout):
    gitdir = checkout / ".libra"
    if gitdir.is_file():
        prefix, separator, target = gitdir.read_text(encoding="utf-8").partition(":")
        if prefix != "gitdir" or not separator or not target.strip():
            raise ValueError(f"invalid Libra metadata pointer: {gitdir}")
        gitdir = checkout / target.strip()
    elif not gitdir.is_symlink() and not gitdir.exists():
        return None
    gitdir = gitdir.resolve(strict=True)
    common = gitdir / "commondir"
    if common.is_symlink() or common.exists():
        target = common.read_text(encoding="utf-8").strip()
        if not target:
            raise ValueError(f"empty Libra commondir: {common}")
        gitdir = (gitdir / target).resolve(strict=True)
    return gitdir / "libra.db"


def file_fingerprint(path):
    try:
        st = path.stat()
    except FileNotFoundError:
        return None
    return (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns)


def snapshot(database):
    if database is None:
        return None
    try:
        stat = database.stat()
    except FileNotFoundError:
        if database.is_symlink():
            raise
        return None
    resolved = database.resolve(strict=True)
    wal_path = Path(f"{resolved}-wal")
    for _attempt in range(3):
        pre = (file_fingerprint(resolved), file_fingerprint(wal_path))
        with tempfile.TemporaryDirectory(prefix="libra-schema-snapshot-") as tmpdir:
            copy_db = Path(tmpdir) / resolved.name
            shutil.copy2(resolved, copy_db)
            if wal_path.exists():
                shutil.copy2(wal_path, Path(f"{copy_db}-wal"))
            post = (file_fingerprint(resolved), file_fingerprint(wal_path))
            if pre != post:
                continue
            with closing(sqlite3.connect(copy_db.as_uri() + "?mode=ro", uri=True)) as db:
                db.execute("BEGIN")
                schema = tuple(db.execute(
                    "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name"
                ))
                receipts = ()
                if any(row[:2] == ("table", "schema_versions") for row in schema):
                    receipts = tuple(db.execute("SELECT * FROM schema_versions ORDER BY version, name"))
                cookie = db.execute("PRAGMA schema_version").fetchone()[0]
            return (stat.st_dev, stat.st_ino), cookie, schema, receipts
    raise OSError(f"database changed concurrently while taking snapshot: {database}")


def protected_databases(checkout_db, env_value):
    databases = []
    seen = set()

    def add_storage_dir(storage_dir):
        if storage_dir is None:
            return
        for rel in ("libra.db", Path("private") / "capture.db"):
            candidate = storage_dir / rel
            key = str(candidate)
            if key not in seen:
                seen.add(key)
                databases.append(candidate)

    if checkout_db is not None:
        add_storage_dir(checkout_db.parent)
    if env_value:
        for entry in env_value.split(os.pathsep):
            if not entry:
                continue
            storage = Path(entry)
            if not storage.is_absolute() or not storage.is_dir():
                raise ValueError(
                    "LIBRA_PROTECTED_REPO_STORAGE must contain existing absolute storage directories"
                )
            resolved_dir = storage.resolve(strict=True)
            add_storage_dir(resolved_dir)
            common = resolved_dir / "commondir"
            if common.is_symlink() or common.exists():
                target = common.read_text(encoding="utf-8").strip()
                if target:
                    add_storage_dir((resolved_dir / target).resolve(strict=True))
    return databases


def report_change(database, before, after):
    print(f"Test gate failed: repository SQLite schema changed at {database}", file=sys.stderr)
    if before is None or after is None:
        print("  Repository database was created or removed.", file=sys.stderr)
        return
    if before[0] != after[0]:
        print("  Repository database was replaced.", file=sys.stderr)
    print(f"  SQLite schema version: {before[1]} -> {after[1]}", file=sys.stderr)
    old_objects = {row[:2]: row[2:] for row in before[2]}
    new_objects = {row[:2]: row[2:] for row in after[2]}
    for kind, name in sorted(old_objects.keys() | new_objects.keys()):
        if old_objects.get((kind, name)) != new_objects.get((kind, name)):
            print(f"  Changed {kind}: {name}", file=sys.stderr)
    for receipt in sorted(set(after[3]) - set(before[3])):
        print(f"  Added or changed migration receipt: {receipt[:2]}", file=sys.stderr)
    for receipt in sorted(set(before[3]) - set(after[3])):
        print(f"  Removed or changed migration receipt: {receipt[:2]}", file=sys.stderr)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--checkout", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command:
        parser.error("a test command is required after --")

    try:
        checkout_arg = args.checkout if args.checkout.is_absolute() else (Path.cwd() / args.checkout)
        checkout = checkout_arg.resolve(strict=True)
        database = repository_database(checkout)
        extra_env = os.environ.get("LIBRA_PROTECTED_REPO_STORAGE")
        watched = protected_databases(database, extra_env)
        before_map = {db_path: snapshot(db_path) for db_path in watched}
        changed = False
        try:
            environment = os.environ.copy()
            if database is not None:
                protected = environment.get("LIBRA_PROTECTED_REPO_STORAGE")
                paths = [protected, str(database.parent)] if protected else [str(database.parent)]
                environment["LIBRA_PROTECTED_REPO_STORAGE"] = os.pathsep.join(paths)
            status = subprocess.call(command, env=environment)
        finally:
            checkout_after = checkout_arg.resolve(strict=True)
            selected_after = repository_database(checkout_after)
            watched_after = protected_databases(selected_after, extra_env)
            if checkout != checkout_after or watched != watched_after:
                changed = True
                report_change(selected_after or database, before_map.get(database), snapshot(selected_after))
            for db_path in watched_after:
                before = before_map.get(db_path)
                after = snapshot(db_path)
                if before != after:
                    changed = True
                    report_change(db_path, before, after)
    except (OSError, ValueError, sqlite3.Error) as error:
        print(f"Test gate could not verify the repository schema: {error}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        return 130
    if changed:
        return 1
    return status if status >= 0 else 128 - status


if __name__ == "__main__":
    sys.exit(main())
