#!/usr/bin/env python3
"""
API key manager for the llm_api_converter gateway.

Manages the DynamoDB API-key table used by `src/middleware/auth.rs` /
`src/db/repositories/api_key.rs`. The table's partition key is `api_key` and the
schema mirrors `ApiKey` in `src/db/models.rs`.

Primary use case: ROTATE a (possibly leaked) key — mint a replacement that
inherits the old key's attributes, then deactivate the old one.

Requires: boto3, and AWS credentials with DynamoDB access to the target account.

Examples
--------
  # Rotate a leaked key (creates new key inheriting old attrs, deactivates old)
  python manage_api_keys.py rotate --region us-east-1 \
      --old sk-XXXX-OLD-KEY-TO-ROTATE

  # Create a brand-new key
  python manage_api_keys.py create --region us-east-1 \
      --user-id alice --name "alice-default" --rate-limit 100

  # List keys
  python manage_api_keys.py list --region us-east-1

  # Deactivate / delete
  python manage_api_keys.py deactivate --region us-east-1 --key sk-... --reason leaked
  python manage_api_keys.py delete     --region us-east-1 --key sk-...
"""
import argparse
import secrets
import sys
import time
import uuid

try:
    import boto3
    from botocore.exceptions import ClientError
except ImportError:
    sys.exit("boto3 is required: pip install boto3")

DEFAULT_TABLE = "anthropic-proxy-api-keys"


def gen_key() -> str:
    """Generate a key in the gateway's `sk-<uuid>` style (auth.rs accepts any string)."""
    return f"sk-{uuid.uuid4()}"


def table(region: str, table_name: str):
    return boto3.resource("dynamodb", region_name=region).Table(table_name)


def get_key(tbl, api_key: str):
    return tbl.get_item(Key={"api_key": api_key}).get("Item")


def put_key(tbl, item: dict):
    # Numbers must be ints/Decimals for DynamoDB; cast budgets via Decimal if present.
    tbl.put_item(Item=item)


def now_ts() -> int:
    return int(time.time())


def cmd_create(tbl, args):
    api_key = args.key or gen_key()
    if get_key(tbl, api_key):
        sys.exit(f"Key already exists: {api_key}")
    item = {
        "api_key": api_key,
        "user_id": args.user_id,
        "name": args.name or f"{args.user_id}-key",
        "created_at": now_ts(),
        "updated_at": now_ts(),
        "is_active": True,
        "rate_limit": int(args.rate_limit),
        "service_tier": args.service_tier,
    }
    if args.owner_name:
        item["owner_name"] = args.owner_name
    if args.role:
        item["role"] = args.role
    put_key(tbl, item)
    print("Created API key:")
    print(f"  api_key      = {api_key}")
    print(f"  user_id      = {item['user_id']}")
    print(f"  rate_limit   = {item['rate_limit']}")
    print(f"  service_tier = {item['service_tier']}")
    print("\n⚠  Store this key securely — it is not retrievable later in plaintext.")


def cmd_rotate(tbl, args):
    old = get_key(tbl, args.old)
    if not old:
        sys.exit(f"Old key not found: {args.old}")

    new_key = args.new or gen_key()
    if get_key(tbl, new_key):
        sys.exit(f"New key already exists: {new_key}")

    # New key inherits the old key's attributes (user, tier, limits, budget caps),
    # but resets usage counters and gets a fresh created_at.
    inherited = dict(old)
    inherited["api_key"] = new_key
    inherited["is_active"] = True
    inherited["created_at"] = now_ts()
    inherited["updated_at"] = now_ts()
    inherited.pop("deactivated_reason", None)
    # Reset month-to-date usage so the new key starts clean.
    for f in ("budget_used", "budget_used_mtd"):
        if f in inherited:
            inherited[f] = 0
    inherited.pop("budget_mtd_month", None)
    if args.name:
        inherited["name"] = args.name

    put_key(tbl, inherited)
    print(f"✓ Created replacement key: {new_key}")

    if args.keep_old_active:
        print("• Left OLD key ACTIVE (--keep-old-active given).")
    else:
        tbl.update_item(
            Key={"api_key": args.old},
            UpdateExpression="SET is_active = :f, deactivated_reason = :r, updated_at = :u",
            ExpressionAttributeValues={
                ":f": False,
                ":r": args.reason,
                ":u": now_ts(),
            },
        )
        print(f"✓ Deactivated OLD key: {args.old}  (reason: {args.reason})")

    print("\n=== ROTATION COMPLETE ===")
    print(f"NEW api_key = {new_key}")
    print("Update your clients (ANTHROPIC_API_KEY / x-api-key) to the new key.")
    print("⚠  Store it securely — not retrievable later in plaintext.")


def cmd_deactivate(tbl, args):
    if not get_key(tbl, args.key):
        sys.exit(f"Key not found: {args.key}")
    tbl.update_item(
        Key={"api_key": args.key},
        UpdateExpression="SET is_active = :f, deactivated_reason = :r, updated_at = :u",
        ExpressionAttributeValues={":f": False, ":r": args.reason, ":u": now_ts()},
    )
    print(f"✓ Deactivated: {args.key}  (reason: {args.reason})")


def cmd_delete(tbl, args):
    if not get_key(tbl, args.key):
        sys.exit(f"Key not found: {args.key}")
    if not args.yes:
        confirm = input(f"Permanently DELETE {args.key}? [y/N] ").strip().lower()
        if confirm != "y":
            sys.exit("Aborted.")
    tbl.delete_item(Key={"api_key": args.key})
    print(f"✓ Deleted: {args.key}")


def cmd_list(tbl, args):
    items, kwargs = [], {}
    while True:
        resp = tbl.scan(**kwargs)
        items.extend(resp.get("Items", []))
        if "LastEvaluatedKey" not in resp:
            break
        kwargs["ExclusiveStartKey"] = resp["LastEvaluatedKey"]

    if not items:
        print("(no keys)")
        return
    print(f"{'api_key':<48} {'active':<7} {'user_id':<16} {'rate':<8} tier")
    print("-" * 90)
    for it in sorted(items, key=lambda x: x.get("created_at", 0)):
        masked = it["api_key"][:12] + "…" if not args.show_full else it["api_key"]
        print(
            f"{masked:<48} {str(it.get('is_active', False)):<7} "
            f"{it.get('user_id', '-'):<16} {str(it.get('rate_limit', '-')):<8} "
            f"{it.get('service_tier', '-')}"
        )


def main():
    p = argparse.ArgumentParser(description="Manage llm_api_converter API keys in DynamoDB.")
    p.add_argument("--region", required=True, help="AWS region of the key table (e.g. us-east-1)")
    p.add_argument("--table", default=DEFAULT_TABLE, help=f"table name (default: {DEFAULT_TABLE})")
    sub = p.add_subparsers(dest="cmd", required=True)

    c = sub.add_parser("create", help="create a new key")
    c.add_argument("--user-id", required=True)
    c.add_argument("--name")
    c.add_argument("--key", help="use a specific key string instead of generating one")
    c.add_argument("--rate-limit", default=100, type=int)
    c.add_argument("--service-tier", default="default")
    c.add_argument("--owner-name")
    c.add_argument("--role")

    r = sub.add_parser("rotate", help="replace a key: mint new (inherits attrs) + deactivate old")
    r.add_argument("--old", required=True, help="the key to rotate out")
    r.add_argument("--new", help="specific new key string (default: generated)")
    r.add_argument("--name", help="override name on the new key")
    r.add_argument("--reason", default="rotated", help="deactivation reason for the old key")
    r.add_argument("--keep-old-active", action="store_true", help="do NOT deactivate the old key")

    d = sub.add_parser("deactivate", help="deactivate a key (is_active=false)")
    d.add_argument("--key", required=True)
    d.add_argument("--reason", default="deactivated")

    x = sub.add_parser("delete", help="permanently delete a key")
    x.add_argument("--key", required=True)
    x.add_argument("--yes", action="store_true", help="skip confirmation")

    l = sub.add_parser("list", help="list keys")
    l.add_argument("--show-full", action="store_true", help="print full keys (default: masked)")

    args = p.parse_args()
    tbl = table(args.region, args.table)
    try:
        {
            "create": cmd_create,
            "rotate": cmd_rotate,
            "deactivate": cmd_deactivate,
            "delete": cmd_delete,
            "list": cmd_list,
        }[args.cmd](tbl, args)
    except ClientError as e:
        sys.exit(f"DynamoDB error: {e.response['Error'].get('Message', e)}")


if __name__ == "__main__":
    main()
