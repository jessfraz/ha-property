"""Exercise the registered panel component with Mail documents and a real ledger."""

import asyncio
import json
import re
from collections.abc import AsyncIterator
from pathlib import Path

import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from playwright.async_api import Page, Route, expect

from tests_web.conftest import PropertyBackend

ASSETS = Path(__file__).resolve().parents[1] / "custom_components/property/frontend"
PANEL = "/0123abcd_property"
INGRESS = "/api/hassio_ingress/fictional-property"
REFERENCE = "/00000000-0000-4000-8000-000000000001/demo-letter"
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
        if path == f"{selected}/revisions/7/ocr":
            return web.json_response({"pages": [OCR]})
        if path == f"{selected}/revisions/7/pdf":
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

    async def sidebar(_: web.Request) -> web.Response:
        return web.Response(
            content_type="text/html",
            text=f"""<!doctype html><home-assistant></home-assistant>
<iframe title="Property app" src="{INGRESS}/" style="width:100%;height:95vh"></iframe>
<script>
const root = document.querySelector('home-assistant');
root.hass = {{
  user: {{is_admin: true}},
  panels: {{'{PANEL[1:]}': {{
    url_path: '{PANEL[1:]}', component_name: 'app', config: {{addon: '{PANEL[1:]}'}},
  }}}},
  fetchWithAuth: (path, options) => fetch(path, options),
}};
const frame = document.querySelector('iframe');
const notify = () => frame.contentWindow.postMessage({{
  type: 'home-assistant/properties',
  route: {{prefix: '{PANEL}', path: location.pathname.slice('{PANEL}'.length)}},
}}, location.origin);
addEventListener('message', event => {{
  if (event.source !== frame.contentWindow || event.origin !== location.origin) return;
  const {{type, path, options}} = event.data;
  if (type === 'home-assistant/navigate') {{
    history[options?.replace ? 'replaceState' : 'pushState'](options?.data, '', path);
    notify();
  }}
  if (type === 'home-assistant/subscribe-properties') notify();
}});
addEventListener('popstate', notify);
</script>""",
        )

    async def ingress(request: web.Request) -> web.Response:
        tail = request.path.removeprefix(INGRESS) or "/"
        headers = {"X-Ingress-Path": INGRESS, "X-Remote-User-Id": "fictional-admin"}
        async with property_backend.session.get(
            property_backend.ingress_origin + tail,
            params=request.query,
            headers=headers,
        ) as upstream:
            return web.Response(
                status=upstream.status,
                body=await upstream.read(),
                headers={
                    name: upstream.headers[name]
                    for name in ("Content-Type", "Content-Security-Policy")
                    if name in upstream.headers
                },
            )

    async def legacy(request: web.Request) -> web.Response:
        path = REFERENCE + "/" if request.path.endswith("/") else REFERENCE
        shell_exists = "standalone" not in request.query
        panels = (
            {
                PANEL[1:]: {
                    "url_path": PANEL[1:],
                    "component_name": "app",
                    "config": {"addon": PANEL[1:]},
                }
            }
            if shell_exists
            else {}
        )
        return web.Response(
            content_type="text/html",
            text=f"""<!doctype html><home-assistant></home-assistant>
<property-mail-review></property-mail-review>
<script type="module">
import '/property-review-assets/mail-review.js';
const root = document.querySelector('home-assistant');
root.hass = {{user: {{is_admin: true}}, panels: {json.dumps(panels)},
  fetchWithAuth: (path, options) => fetch(path, options)}};
const review = document.querySelector('property-mail-review');
review.hass = root.hass;
review.route = {{path: {json.dumps(path)}}};
</script>""",
        )

    async def kit(_: web.Request) -> web.Response:
        async with property_backend.session.get(
            property_backend.ingress_origin + "/kit.js"
        ) as response:
            return web.Response(
                body=await response.read(), content_type="text/javascript"
            )

    app.router.add_get("/", host)
    app.router.add_get(PANEL, sidebar)
    app.router.add_get(PANEL + "/{tail:.*}", sidebar)
    app.router.add_get(INGRESS + "/{tail:.*}", ingress)
    app.router.add_get("/property-mail-review/{tail:.*}", legacy)
    app.router.add_get("/api/ha_mail/v1/instances/{path:.*}", mail)
    app.router.add_post("/api/property/v1/{path:.*}", property_request)
    app.router.add_get("/assets/kit.js", kit)
    app.router.add_static("/assets/", ASSETS)
    app.router.add_get("/property-review-assets/kit.js", kit)
    app.router.add_static("/property-review-assets/", ASSETS)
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


@pytest.mark.parametrize("width", [390, 1180])
async def test_recorded_mail_evidence_stays_in_property_on_reload_and_back(
    page: Page, mail_panel: str, width: int
) -> None:
    await page.set_viewport_size({"width": width, "height": 880})
    await page.goto(mail_panel)
    await page.get_by_role("button", name="Preview notice").click()
    await page.get_by_role("button", name="Add reviewed bill").click()
    await expect(page.get_by_text("Bill added to Property.")).to_be_visible()

    await page.goto(mail_panel.rstrip("/") + PANEL)
    app = page.frame_locator('iframe[title="Property app"]')
    await app.get_by_role("link", name="Bills", exact=True).click()
    await app.get_by_role("link", name=re.compile(r"^View bill")).first.click()
    bill = app.get_by_role("dialog")
    await expect(bill).to_be_visible()
    await expect(page).to_have_url(re.compile(r"/bills/bill/[^/]+$"))
    previous = page.url
    source = bill.get_by_role("link", name="View original Mail scan")
    await expect(source).to_have_attribute(
        "href", re.compile(PANEL + "/mail-review" + REFERENCE + r"/7/[a-f0-9]{64}$")
    )
    await source.click()
    await expect(bill).to_be_hidden()
    await expect(app.get_by_role("heading", name="Original Mail scan")).to_be_visible()
    assert len(page.context.pages) == 1
    assert await app.locator("body").evaluate("body => body.scrollWidth <= innerWidth")
    await expect(app.get_by_role("button", name="Add reviewed bill")).to_have_count(0)
    document_url = page.url
    await app.get_by_role("button", name="View original PDF").click()
    original = app.get_by_role("link", name="Open PDF in a new tab")
    await expect(original).to_be_visible()
    blob_url = await original.get_attribute("href")
    assert blob_url and blob_url.startswith("blob:")
    document = await page.evaluate("async url => (await fetch(url)).text()", blob_url)
    assert document.startswith("%PDF-")
    viewer = app.locator('iframe[title="Original scanned bill"]')
    if await page.evaluate("navigator.pdfViewerEnabled"):
        await expect(viewer).to_be_visible()
        await expect(viewer).to_have_attribute("src", blob_url)
    else:
        await expect(viewer).to_have_count(0)
    await page.reload()
    await expect(app.get_by_role("button", name="View original PDF")).to_be_visible()
    await expect(page).to_have_url(document_url)
    await page.go_back()
    await expect(page).to_have_url(previous)
    await expect(bill).to_be_visible()
    await page.go_forward()
    await expect(page).to_have_url(document_url)
    await expect(app.get_by_role("button", name="View original PDF")).to_be_visible()


async def test_incoming_mail_review_keeps_editable_preview_in_property(
    page: Page, mail_panel: str
) -> None:
    review_url = mail_panel.rstrip("/") + PANEL + "/mail-review" + REFERENCE
    await page.goto(review_url)
    app = page.frame_locator('iframe[title="Property app"]')
    await expect(app.get_by_role("heading", name="Review tax notice")).to_be_visible()
    await expect(
        app.get_by_role("heading", name="Printed bill details")
    ).to_be_visible()
    for width in (336, 700):
        await page.set_viewport_size({"width": width, "height": 720})
        fields = app.locator("property-mail-review").locator(
            "input[type=date], input[type=datetime-local]"
        )
        await expect(fields).to_have_count(5)
        assert await fields.evaluate_all(
            """fields => fields.every(field => {
              const box = field.getBoundingClientRect();
              const owner = field.closest('label').getBoundingClientRect();
              return box.height >= 44 && box.right <= owner.right + 1
                && parseFloat(getComputedStyle(field).fontSize) >= 16;
            })"""
        )
    await app.get_by_label("Notice date").fill("2026-07-04")
    await expect(page).to_have_url(review_url)
    await page.reload()
    await expect(app.get_by_label("Notice date")).to_have_value("2026-07-03")
    await app.get_by_role("button", name="Preview notice").click()
    await expect(
        app.get_by_role("heading", name="Confirm supplemental bill")
    ).to_be_visible()


@pytest.mark.parametrize("embedded", [True, False])
async def test_failed_review_can_retry_without_resetting_a_draft(
    page: Page, mail_panel: str, embedded: bool
) -> None:
    url = mail_panel.rstrip("/") + (
        PANEL + "/mail-review" + REFERENCE
        if embedded
        else "/property-mail-review" + REFERENCE + "?standalone=1"
    )
    failed = False

    async def fail_first(route: Route) -> None:
        nonlocal failed
        if not failed:
            failed = True
            await route.fulfill(status=503)
        else:
            await route.continue_()

    await page.route("**/api/ha_mail/v1/instances/*/items/demo-letter", fail_first)
    await page.goto(url)
    app = page.frame_locator('iframe[title="Property app"]') if embedded else page
    await expect(
        app.get_by_text("The app could not confirm", exact=False)
    ).to_be_visible()
    retry = app.get_by_role("button", name="Retry", exact=True)
    await expect(retry).to_be_visible()
    if embedded:
        await app.locator('nav summary[aria-label="More views"]').click()
        await app.get_by_role("button", name="Refresh Property").click()
    else:
        await retry.click()
    notice_date = app.get_by_label("Notice date")
    await expect(notice_date).to_have_value("2026-07-03")
    await expect(retry).to_be_hidden()
    if embedded:
        await notice_date.fill("2026-07-04")
        await app.locator('nav summary[aria-label="More views"]').click()
        await app.get_by_role("button", name="Refresh Property").click()
        await app.locator('nav summary[aria-label="More views"]').click()
        await expect(app.get_by_role("button", name="Refresh Property")).to_be_enabled()
        await expect(notice_date).to_have_value("2026-07-04")


async def test_dark_review_has_one_main_and_readable_installments(
    page: Page, mail_panel: str
) -> None:
    await page.emulate_media(color_scheme="dark")
    await page.goto(mail_panel.rstrip("/") + PANEL + "/mail-review" + REFERENCE)
    app = page.frame_locator('iframe[title="Property app"]')
    await app.get_by_role("button", name="Preview notice").click()
    row = app.locator("article").filter(has_text="$123.45")
    await expect(row).to_be_visible()
    contrast = await row.evaluate("""row => {
      const luminance = value => value.match(/\\d+/g).slice(0, 3)
        .map(part => Number(part) / 255)
        .map(part => part < .04045 ? part / 12.92 : ((part + .055) / 1.055) ** 2.4)
        .reduce((sum, part, i) => sum + part * [.2126, .7152, .0722][i], 0);
      const a = luminance(getComputedStyle(row.querySelector('strong')).color);
      const b = luminance(getComputedStyle(row).backgroundColor);
      return (Math.max(a, b) + .05) / (Math.min(a, b) + .05);
    }""")
    assert contrast >= 4.5
    await expect(app.get_by_role("main")).to_have_count(1)


async def test_legacy_mail_review_migrates_only_with_a_registered_property_app(
    page: Page, mail_panel: str
) -> None:
    # A review must expose the right heading while its shadow stylesheet loads.
    await page.route("**/mail-review.css", lambda route: route.abort())
    base = mail_panel.rstrip("/")
    legacy = base + "/property-mail-review" + REFERENCE
    await page.goto(legacy + "/")
    await expect(page).to_have_url(base + PANEL + "/mail-review" + REFERENCE)
    await page.reload()
    app = page.frame_locator('iframe[title="Property app"]')
    await expect(
        app.get_by_role("heading", name="Printed bill details")
    ).to_be_visible()

    await expect(app.get_by_role("heading", level=1)).to_have_count(1)
    await expect(app.get_by_role("heading", name="Review tax notice")).to_be_visible()

    await page.goto(legacy + "?standalone=1")
    await expect(page).to_have_url(legacy + "?standalone=1")
    await expect(
        page.get_by_role("heading", name="Printed bill details")
    ).to_be_visible()
    await expect(page.get_by_role("heading", level=1)).to_have_count(1)
    await expect(page.get_by_role("heading", name="Review tax notice")).to_be_visible()


@pytest.mark.parametrize(
    ("revision", "warning"),
    [(6, "newer version of this item"), (7, "scan text changed")],
)
async def test_unverified_original_cannot_expose_mail_documents(
    page: Page, mail_panel: str, revision: int, warning: str
) -> None:
    await page.goto(
        mail_panel.rstrip("/")
        + PANEL
        + "/mail-review"
        + REFERENCE
        + f"/{revision}/"
        + "0" * 64
    )
    app = page.frame_locator('iframe[title="Property app"]')
    await expect(app.get_by_text(warning, exact=False)).to_be_visible()
    await expect(app.get_by_role("button", name="View original PDF")).to_have_count(0)
    await expect(app.get_by_text("Read scanned text", exact=True)).to_have_count(0)
