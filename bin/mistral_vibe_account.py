"""Read the pinned Vibe CLI's plan and raw Vibe billing flags without a model turn."""
import asyncio
import json
import sys


async def read_account():
    from vibe import __version__
    from vibe.app_server._billing import HttpBillingGateway
    from vibe.core.config import load_dotenv_values
    from vibe.core.platform_auth import ApiKeyPlatformCredentialProvider
    from vibe.setup.auth.whoami import HttpAccountGateway

    load_dotenv_values()
    credential = ApiKeyPlatformCredentialProvider("MISTRAL_API_KEY", bypass_oidc=True).pinned()
    account, billing = await asyncio.gather(
        HttpAccountGateway().read(base_url="https://console.mistral.ai", credentials=credential),
        HttpBillingGateway().read(api_base="https://api.mistral.ai/v1", credentials=credential),
    )
    budget = billing.budget.vibe_budget if billing.budget else None
    return {
        "version": __version__,
        "scope": account.plan_type.value,
        "plan": account.plan_name,
        "billing_plan": billing.subscription.plan_name if billing.subscription else None,
        "subscription_payg": billing.subscription.vibe_payg_enabled if billing.subscription else None,
        "budget_payg": budget.payg_enabled if budget else None,
        "budget": budget.initial_budget if budget else None,
        "used_percent": budget.usage_percentage if budget else None,
    }


if __name__ == "__main__":
    try:
        print(json.dumps(asyncio.run(read_account()), allow_nan=False))
    except Exception:
        sys.exit(1)
