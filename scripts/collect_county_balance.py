#!/usr/bin/env python3
"""Read the ordinary county inquiry in existing Chrome; preview or apply privately."""

import argparse
import asyncio
import json
import re
import subprocess
import sys
from urllib.parse import urlsplit

from playwright.async_api import Page, async_playwright


def property_command(
    binary: str, transport: str, arguments: list[str], payload: object = None
) -> dict[str, object]:
    result = subprocess.run(
        [binary, "--transport", transport, *arguments],
        input=None if payload is None else json.dumps(payload),
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    if result.returncode:
        raise ValueError("property_command_failed")
    value = json.loads(result.stdout)
    if not isinstance(value, dict) or not isinstance(value.get("body"), dict):
        raise ValueError("invalid_property_response")
    return value


def county_page(page: Page) -> None:
    if urlsplit(page.url).hostname != "vcheck.ttc.lacounty.gov":
        raise ValueError("county_page_changed")


async def collect(parcel: str) -> str:
    # Connect only to the user's existing local Chrome. No browser is launched.
    async with async_playwright() as playwright:
        # Keep the borrowed context's media, focus and download settings intact.
        browser = await playwright.chromium.connect_over_cdp(
            "http://127.0.0.1:9222", no_defaults=True
        )
        if not browser.contexts:
            raise ValueError("existing_chrome_required")
        browser_session = await browser.new_browser_cdp_session()
        created_ids: set[str] = set()
        pages = [await browser.contexts[0].new_page()]
        try:
            page = pages[0]
            tab_session = await page.context.new_cdp_session(page)
            target = await tab_session.send("Target.getTargetInfo")
            created_ids.add(target["targetInfo"]["targetId"])

            def remember_popup(popup: Page) -> None:
                pages.append(popup)

            page.on("popup", remember_popup)
            await page.goto(
                "https://vcheck.ttc.lacounty.gov/",
                wait_until="domcontentloaded",
                timeout=30000,
            )
            county_page(page)
            await page.get_by_role("button", name="Submit", exact=True).click()
            link = page.get_by_role("link", name=re.compile("^Property Tax Inquiry"))
            await link.wait_for(state="visible", timeout=15000)
            county_page(page)
            await link.click()
            await page.locator("input[name=mapbook]").wait_for(state="visible")
            county_page(page)
            await page.locator("input[name=mapbook]").fill(parcel[:4])
            await page.locator("input[name=page]").fill(parcel[4:7])
            await page.locator("input[name=parcel]").fill(parcel[7:])
            county_page(page)
            await page.locator("input[type=submit][name=submit]").click()
            await page.locator("#inquirebutton").wait_for(state="visible")
            county_page(page)
            await page.locator("#inquirebutton").click()
            await page.wait_for_function(
                "document.body.innerText.includes('Last updated') && "
                "document.body.innerText.includes('Tax Status:')",
                timeout=15000,
            )
            county_page(page)
            return await page.locator("body").inner_text()
        finally:
            # All task tabs, including inquiry popups, belong to this collector.
            # Disconnecting Playwright must leave the user's browser running.
            cleanup_error: Exception | None = None
            for created in reversed(pages):
                try:
                    if not created.is_closed():
                        try:
                            tab_session = await created.context.new_cdp_session(created)
                            target = await tab_session.send("Target.getTargetInfo")
                            created_ids.add(target["targetInfo"]["targetId"])
                        finally:
                            await created.close()
                except Exception as error:
                    # One failed lookup or close must not leak the other pages.
                    if cleanup_error is None:
                        cleanup_error = error
            targets = await browser_session.send("Target.getTargets")
            if created_ids.intersection(
                target["targetId"] for target in targets["targetInfos"]
            ):
                raise ValueError("chrome_cleanup_failed")
            if cleanup_error is not None:
                raise cleanup_error


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", default="ha-property")
    parser.add_argument(
        "--transport", choices=("native", "home-assistant"), default="home-assistant"
    )
    parser.add_argument(
        "--apply", action="store_true", help="Apply the exact preview once"
    )
    arguments = parser.parse_args()
    state = property_command(arguments.cli, arguments.transport, ["show"])
    body = state["body"]
    if not isinstance(body, dict):
        raise ValueError("invalid_property_response")
    binding = body.get("property")
    if not isinstance(binding, dict) or not isinstance(binding.get("key"), dict):
        raise ValueError("confirmed_property_required")
    key = binding["key"]
    if key.get("jurisdiction") != "06037":
        raise ValueError("county_not_supported")
    parcel = key.get("parcel")
    if not isinstance(parcel, str) or re.fullmatch(r"[0-9 -]{10,20}", parcel) is None:
        raise ValueError("confirmed_parcel_invalid")
    parcel = parcel.replace("-", "").replace(" ", "")
    if len(parcel) != 10:
        raise ValueError("confirmed_parcel_invalid")
    text = asyncio.run(collect(parcel))
    preview = property_command(
        arguments.cli,
        arguments.transport,
        ["imports", "county-balance-preview", "--input", "-"],
        {"text": text},
    )
    document = preview["body"]
    if not isinstance(document, dict):
        raise ValueError("invalid_preview")
    output = {
        "phase": "previewed",
        "added": document.get("added"),
        "duplicates": document.get("duplicates"),
    }
    if arguments.apply:
        operation_id = "county-browser-" + str(document["hash"])
        print(
            json.dumps(
                {
                    "phase": "apply_requested",
                    "idempotency_key": operation_id,
                    "expected_revision": document["revision"],
                }
            ),
            flush=True,
        )
        receipt = property_command(
            arguments.cli,
            arguments.transport,
            [
                "imports",
                "apply",
                "--preview",
                "-",
                "--if-match",
                str(preview["etag"]),
                "--idempotency-key",
                operation_id,
            ],
            preview,
        )
        output = {"phase": "applied", "result": receipt["body"]}
    # The page, confirmed parcel and exact preview never enter files or stdout.
    print(json.dumps(output))


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        # Browser errors can contain entered fields and private response bodies.
        print(
            json.dumps({"phase": "failed", "error": type(error).__name__}),
            file=sys.stderr,
        )
        sys.exit(1)
