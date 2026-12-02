"""Validate the tier an existing Autopilot Codex selection will request."""


def validate_codex_tier(host, model, saved, advertised):
    if "service_tier" in saved:
        tier = saved["service_tier"]
    else:
        tier = "priority" if model.endswith("-fast") else None
    if tier is None:
        return

    if "service_tiers" not in advertised:
        supported = ["priority"] if advertised.get("supports_fast") is True else []
    else:
        tiers = advertised["service_tiers"]
        if not isinstance(tiers, list) or any(
            not isinstance(row, dict) or not isinstance(row.get("id"), str) for row in tiers
        ):
            raise ValueError(f"{host}: 선택 모델의 tier 목록 확인 실패 ({model})")
        supported = [row["id"] for row in tiers]
    if isinstance(tier, str) and tier in supported:
        return

    name = {"priority": "fast"}.get(tier, tier) if isinstance(tier, str) else tier
    raise ValueError(f"{host}: 선택 모델이 {name}를 지원하지 않음 ({model}, 지원 tier: {supported})")
