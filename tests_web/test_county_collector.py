"""Exercise the collector's real browser ownership without county requests."""

import asyncio
from collections.abc import Callable
from typing import Never

import pytest
from playwright.async_api import Browser, BrowserContext, BrowserType, CDPSession, Page

from scripts import collect_county_balance


@pytest.mark.parametrize(
    "failure",
    ["navigation", "registration", "identity", "popup_identity", "popup_close"],
)
async def test_collector_closes_owned_pages_after_setup_or_navigation_failure(
    page: Page, monkeypatch: pytest.MonkeyPatch, failure: str
) -> None:
    browser = page.context.browser
    assert browser is not None
    registry = await browser.new_browser_cdp_session()
    owned: list[Page] = []
    target_ids: set[str] = set()
    connection_policies: list[bool] = []
    original_new_page = BrowserContext.new_page
    original_cdp = BrowserContext.new_cdp_session
    original_close = Page.close

    async def remember(created: Page) -> None:
        owned.append(created)
        session = await original_cdp(created.context, created)
        result = await session.send("Target.getTargetInfo")
        target_ids.add(result["targetInfo"]["targetId"])

    async def borrow_browser(
        _kind: BrowserType, endpoint_url: str, *, no_defaults: bool = False
    ) -> Browser:
        assert endpoint_url == "http://127.0.0.1:9222"
        connection_policies.append(no_defaults)
        return browser

    async def reject_navigation(url: str, **_options: object) -> Never:
        assert url == "https://vcheck.ttc.lacounty.gov/"
        # A real native popup exercises the registered listener and its cleanup.
        await owned[0].set_content(
            '<a href="about:blank" target="_blank">Owned popup</a>'
        )
        async with owned[0].expect_popup() as opened:
            await owned[0].get_by_role("link", name="Owned popup", exact=True).click()
        popup = await opened.value
        await remember(popup)
        if failure == "popup_close":

            async def close_then_fail() -> Never:
                await original_close(popup)
                raise RuntimeError("bounded_collector_failure")

            monkeypatch.setattr(popup, "close", close_then_fail)
        raise RuntimeError("bounded_collector_failure")

    def reject_registration(event: str, handler: Callable[..., object]) -> Never:
        assert event == "popup" and callable(handler)
        raise RuntimeError("bounded_collector_failure")

    async def reject_identity(method: str) -> Never:
        assert method == "Target.getTargetInfo"
        raise RuntimeError("bounded_collector_failure")

    async def new_page(context: BrowserContext) -> Page:
        created = await original_new_page(context)
        await remember(created)
        monkeypatch.setattr(created, "goto", reject_navigation)
        if failure == "registration":
            monkeypatch.setattr(created, "on", reject_registration)
        return created

    async def new_cdp_session(context: BrowserContext, target: Page) -> CDPSession:
        session = await original_cdp(context, target)
        if (failure == "identity" and target in owned) or (
            failure == "popup_identity" and len(owned) == 2 and target is owned[1]
        ):
            monkeypatch.setattr(session, "send", reject_identity)
        return session

    monkeypatch.setattr(BrowserType, "connect_over_cdp", borrow_browser)
    monkeypatch.setattr(BrowserContext, "new_page", new_page)
    monkeypatch.setattr(BrowserContext, "new_cdp_session", new_cdp_session)
    try:
        with pytest.raises(RuntimeError, match="bounded_collector_failure"):
            await collect_county_balance.collect("0000000001")
        assert len(owned) == (
            2 if failure in {"navigation", "popup_identity", "popup_close"} else 1
        )
        assert all(created.is_closed() for created in owned)
        assert connection_policies == [True]
    finally:
        # Fail-first runs must also close the exact pages allocated by the case.
        for created in reversed(owned):
            if not created.is_closed():
                await created.close()
        for _ in range(20):
            result = await registry.send("Target.getTargets")
            if not target_ids.intersection(
                target["targetId"] for target in result["targetInfos"]
            ):
                break
            await asyncio.sleep(0.05)
        else:
            pytest.fail("Collector test left an owned browser target")
