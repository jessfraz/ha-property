"""Exercise the registered panel component with Mail documents and a real ledger."""

import asyncio
import json
from collections.abc import AsyncIterator
from pathlib import Path

import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from playwright.async_api import Page, expect

from tests_web.conftest import PropertyBackend

ASSETS = Path(__file__).resolve().parents[1] / "custom_components/property/frontend"
OCR = """LOS ANGELES COUNTY
SUPPLEMENTAL SECURED PROPERTY TAX BILL
SUPPLEMENTAL SECURED PROPERTY TAX FOR FISCAL YEAR JULY 1, 2026 TO JUNE 30, 2027
ASSESSOR'S ID. NO. YR SEQ
0000 000 001 26 010 11
BILL DATE : 07/03/2026
1ST INSTALLMENT DUE
$123.45
PAYMENT DUE
12/10/2026
1ST INSTALLMENT DELINQUENT AFTER: 12/10/2026 5:00 PM
2ND INSTALLMENT DUE
$123.46
PAYMENT DUE
04/12/2027
2ND INSTALLMENT DELINQUENT AFTER 04/12/2027 5:00 PM"""


@pytest.fixture
async def mail_panel(property_backend: PropertyBackend) -> AsyncIterator[str]:
    binding = json.loads(
        await asyncio.to_thread(
            (ASSETS.parents[2] / "tests/fixtures/import.example.json").read_text
        )
    )["property"]
    binding["key"]["parcel"] = "0000000001"
    await property_backend.seed(
        {"property": binding, "observations": [], "coverage": []}
    )
    app = web.Application()
    selected = "00000000-0000-4000-8000-000000000001/items/demo-letter"

    async def host(_: web.Request) -> web.Response:
        return web.Response(
            content_type="text/html",
            text="""<!doctype html>
<meta name="viewport" content="width=device-width,initial-scale=1"><style>
body{margin:0;--primary-color:#17649a;--primary-background-color:#f5f5f7;
--primary-text-color:#23242a;--secondary-text-color:#555a60;--card-background-color:white}
</style><property-mail-review></property-mail-review><script type="module">
import '/assets/mail-review.js';
const panel=document.querySelector('property-mail-review');
panel.hass={fetchWithAuth:fetch.bind(window)};
panel.route={path:'/00000000-0000-4000-8000-000000000001/demo-letter'};</script>""",
        )

    async def mail(request: web.Request) -> web.Response:
        path = request.match_info["path"]
        if path == selected:
            return web.json_response(
                {
                    "id": "demo-letter",
                    "sender": "County Tax Collector",
                    "scan_status": "completed",
                    "has_ocr": True,
                    "has_pdf": True,
                    "revision": 7,
                }
            )
        if path == f"{selected}/ocr":
            return web.json_response({"pages": [OCR]})
        if path == f"{selected}/pdf":
            return web.Response(body=b"%PDF-1.4\n%%EOF", content_type="application/pdf")
        raise web.HTTPNotFound

    async def property_request(request: web.Request) -> web.Response:
        body_in = await request.json()
        if request.match_info["path"] == "imports/mail-notice-review":
            assert "pages" not in body_in["scan"]
            body_in["scan"]["pages"] = [OCR]
        status, body = await property_backend.request(
            request.method,
            "/v1/" + request.match_info["path"],
            body_in,
            {"If-Match": request.headers["If-Match"]}
            if "If-Match" in request.headers
            else None,
        )
        return web.json_response(body, status=status)

    app.router.add_get("/", host)
    app.router.add_get("/api/ha_mail/v1/instances/{path:.*}", mail)
    app.router.add_post("/api/property/v1/{path:.*}", property_request)
    app.router.add_static("/assets/", ASSETS)
    async with TestServer(app) as server:
        yield str(server.make_url("/"))


async def test_review_through_original_scan_preview_apply_and_replay(
    page: Page, mail_panel: str
) -> None:
    await page.goto(mail_panel)
    await expect(
        page.get_by_role("heading", name="Printed bill details")
    ).to_be_visible()
    await page.get_by_role("button", name="View original PDF").click()
    await expect(page.get_by_role("link", name="Open PDF in a new tab")).to_be_visible()
    for repeated in [False, True]:
        if repeated:
            await page.reload()
        await expect(page.get_by_label("Notice date")).to_have_value("2026-07-03")
        for i, (date, amount) in enumerate(
            [("2026-12-10", "123.45"), ("2027-04-12", "123.46")], 1
        ):
            group = page.get_by_role("group", name=f"Installment {i}")
            await expect(group.get_by_label("Amount ($)")).to_have_value(amount)
            await expect(group.get_by_label("Due date")).to_have_value(date)
            await expect(group.get_by_label("Delinquent after")).to_have_value(
                date + "T17:00"
            )
        await page.get_by_role("button", name="Preview notice").click()
        if repeated:
            await expect(
                page.get_by_role("heading", name="Already in Property")
            ).to_be_visible()
            await expect(
                page.get_by_role("button", name="Add reviewed bill")
            ).to_have_count(0)
        else:
            await expect(
                page.get_by_role("heading", name="Confirm supplemental bill")
            ).to_be_visible()
            await page.get_by_role("button", name="Add reviewed bill").click()
            await expect(page.get_by_text("Bill added to Property.")).to_be_visible()
