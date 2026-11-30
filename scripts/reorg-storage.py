#!/usr/bin/env python3
"""Move Lavunio S3 objects to the human-readable storage layout.

Default mode is a dry run. Use --apply to copy objects and update PostgreSQL.

Requirements on the server:
  - python3 with boto3
  - docker compose service named "db"
  - .env in the API directory
"""

import argparse
import csv
import io
import json
import os
import posixpath
import subprocess
from pathlib import Path

import boto3
from botocore.config import Config

ROOT = Path(__file__).resolve().parent.parent
ENV_PATH = ROOT / ".env"


def load_env() -> dict[str, str]:
    env = {}
    for raw in ENV_PATH.read_text().splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, value = line.split("=", 1)
        env[key.strip()] = value.strip().strip('"').strip("'")
    return env


ENV = load_env()
BUCKET = ENV["S3_BUCKET"]
PUBLIC_BASE = ENV["S3_PUBLIC_BASE_URL"].rstrip("/")
S3 = boto3.client(
    "s3",
    endpoint_url=ENV["S3_ENDPOINT"],
    region_name=ENV.get("S3_REGION", "auto"),
    aws_access_key_id=ENV["S3_ACCESS_KEY_ID"],
    aws_secret_access_key=ENV["S3_SECRET_ACCESS_KEY"],
    config=Config(s3={"addressing_style": "path"}),
)


def safe_segment(value: str) -> str:
    cleaned = "".join(
        ch if ch.isalnum() or ch in ".-_" else "_" for ch in value.strip()
    ).strip(".")
    return cleaned or "unknown"


def safe_file_name(value: str) -> str:
    name = value.rsplit("/", 1)[-1].rsplit("\\", 1)[-1].strip()
    cleaned = "".join(ch if ch.isalnum() or ch in ".-_" else "_" for ch in name)
    return cleaned.strip("._-")[:120] or "file"


def safe_extension(value: str) -> str:
    ext = value.rsplit(".", 1)[-1].strip().lower()
    cleaned = "".join(ch for ch in ext if ch.isalnum())[:8]
    return cleaned or "bin"


def public_url(key: str) -> str:
    return f"{PUBLIC_BASE}/{key.lstrip('/')}"


def key_from_url(url: str) -> str:
    prefix = PUBLIC_BASE + "/"
    if not url.startswith(prefix):
        raise RuntimeError(f"unexpected public URL: {url}")
    return url[len(prefix):]


def psql(sql: str, csv_mode: bool = False) -> str:
    command = [
        "docker",
        "compose",
        "exec",
        "-T",
        "db",
        "psql",
        "-U",
        "lavunio",
        "-d",
        "lavunio",
    ]
    if csv_mode:
        command += ["--csv", "-t"]
    command += ["-c", sql]
    return subprocess.check_output(command, cwd=ROOT, text=True)


def rows(sql: str) -> list[list[str]]:
    output = psql(sql, csv_mode=True)
    return list(csv.reader(io.StringIO(output))) if output.strip() else []


def sql_literal(value: str) -> str:
    return "'" + value.replace("'", "''") + "'"


def copy_object(old_key: str, new_key: str, apply: bool) -> bool:
    if old_key == new_key:
        return True
    print(f"  copy {old_key} -> {new_key}")
    if not apply:
        return True
    try:
        S3.copy_object(
            Bucket=BUCKET,
            CopySource={"Bucket": BUCKET, "Key": old_key},
            Key=new_key,
        )
        return True
    except Exception as error:  # noqa: BLE001 - report and keep the old URL working
        print(f"  SKIP missing/unreadable object: {old_key}: {error}")
        return False


def mode_prefix(team_slug: str | None, slug: str) -> str:
    mode = safe_segment(slug)
    if team_slug and team_slug.strip():
        return f"teams/{safe_segment(team_slug)}/modes/{mode}"
    return f"modes/{mode}"


def migrate_modes(apply: bool) -> None:
    print("\nMode covers")
    for mode_id, slug, team_slug, cover_url in rows(
        "SELECT m.id, m.slug, t.slug, m.cover_url FROM modes m "
        "LEFT JOIN teams t ON t.id = m.team_id "
        "WHERE m.cover_url IS NOT NULL ORDER BY m.slug;"
    ):
        if not cover_url:
            continue
        old_key = key_from_url(cover_url)
        filename = posixpath.basename(old_key)
        if "." not in filename:
            print(f"  SKIP unknown cover name: {old_key}")
            continue
        stem, extension = filename.rsplit(".", 1)
        digest = stem.rsplit("-", 1)[-1]
        new_key = (
            f"{mode_prefix(team_slug, slug)}/cover-{digest}.{safe_extension(extension)}"
        )
        if old_key == new_key:
            continue
        if not copy_object(old_key, new_key, apply):
            continue
        if apply:
            psql(
                "UPDATE modes SET cover_url = "
                + sql_literal(public_url(new_key))
                + ", updated_at = now() WHERE id = "
                + sql_literal(mode_id)
                + ";"
            )


def migrate_teams(apply: bool) -> None:
    print("\nTeam images")
    for team_id, slug, avatar_url, banner_url in rows(
        "SELECT id, slug, avatar_url, banner_url FROM teams "
        "WHERE avatar_url IS NOT NULL OR banner_url IS NOT NULL ORDER BY slug;"
    ):
        updates = []
        for kind, url in (("avatar", avatar_url), ("banner", banner_url)):
            if not url:
                continue
            old_key = key_from_url(url)
            if old_key.startswith(f"teams/{safe_segment(slug)}/"):
                continue
            new_key = f"teams/{safe_segment(slug)}/{posixpath.basename(old_key)}"
            if copy_object(old_key, new_key, apply):
                updates.append(f"{kind}_url = {sql_literal(public_url(new_key))}")
        if updates and apply:
            psql(
                "UPDATE teams SET "
                + ", ".join(updates)
                + ", updated_at = now() WHERE id = "
                + sql_literal(team_id)
                + ";"
            )


def asset_key(
    team_slug: str | None,
    slug: str,
    version: str,
    asset_id: str,
    kind: str,
    file_name: str,
) -> str:
    base = f"{mode_prefix(team_slug, slug)}/releases/{safe_segment(version)}"
    extension = safe_extension(file_name)
    if kind == "archive":
        return f"{base}/{safe_file_name(file_name)}"
    if kind == "cover":
        return f"{base}/cover-{asset_id}.{extension}"
    if kind == "screenshot":
        return f"{base}/screenshots/{asset_id}.{extension}"
    if kind == "manifest":
        return f"{base}/manifest-{asset_id}.{extension}"
    return f"{base}/other/{asset_id}-{safe_file_name(file_name)}"


def migrate_assets(apply: bool) -> None:
    print("\nRelease assets")
    assets = rows(
        "SELECT a.id, m.slug, t.slug, r.version, a.kind, a.file_name, a.storage_key, "
        "a.parts::text FROM release_assets a "
        "JOIN releases r ON r.id = a.release_id "
        "JOIN modes m ON m.id = r.mode_id "
        "LEFT JOIN teams t ON t.id = m.team_id "
        "ORDER BY m.slug, r.version, a.kind;"
    )
    for asset_id, slug, team_slug, version, kind, file_name, storage_key, parts_text in assets:
        old_key = storage_key or ""
        if not old_key:
            print(f"  SKIP {slug} {version} {kind}: no storage_key")
            continue
        base = f"{mode_prefix(team_slug, slug)}/releases/{safe_segment(version)}"
        if old_key.startswith(base + "/"):
            continue

        parts = json.loads(parts_text) if parts_text else []
        if kind == "archive" and parts:
            old_dir = posixpath.dirname(old_key)
            old_filename = posixpath.basename(old_key)
            prefix = ""
            for part in parts:
                path = safe_file_name(str(part.get("path", "")))
                if old_filename.endswith(path):
                    prefix = old_filename[: -len(path)]
                    break
            new_parts = []
            new_storage_key = None
            for part in parts:
                path = safe_file_name(str(part.get("path", "")))
                old_part_key = f"{old_dir}/{prefix}{path}"
                new_part_key = f"{base}/{path}"
                if not copy_object(old_part_key, new_part_key, apply):
                    new_parts = []
                    break
                part["url"] = public_url(new_part_key)
                new_parts.append(part)
                new_storage_key = new_storage_key or new_part_key
            if not new_parts or not new_storage_key:
                continue
            new_key = new_storage_key
            new_url = public_url(new_key)
            if apply:
                psql(
                    "UPDATE release_assets SET storage_key = "
                    + sql_literal(new_key)
                    + ", url = "
                    + sql_literal(new_url)
                    + ", parts = "
                    + sql_literal(json.dumps(new_parts, ensure_ascii=False))
                    + "::jsonb WHERE id = "
                    + sql_literal(asset_id)
                    + ";"
                )
            continue

        new_key = asset_key(team_slug, slug, version, asset_id, kind, file_name or "")
        if not copy_object(old_key, new_key, apply):
            continue
        if apply:
            psql(
                "UPDATE release_assets SET storage_key = "
                + sql_literal(new_key)
                + ", url = "
                + sql_literal(public_url(new_key))
                + " WHERE id = "
                + sql_literal(asset_id)
                + ";"
            )


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--apply",
        action="store_true",
        help="copy objects and update the database (default: dry run)",
    )
    args = parser.parse_args()
    print(f"bucket={BUCKET} public_base={PUBLIC_BASE} apply={args.apply}")
    migrate_modes(args.apply)
    migrate_teams(args.apply)
    migrate_assets(args.apply)
    print("\nDone." + ("" if args.apply else " Run with --apply to execute."))


if __name__ == "__main__":
    main()
