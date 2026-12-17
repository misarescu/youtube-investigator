"""Export the complete offline stdio contract as one JSON document."""

import argparse
import asyncio
import json
from pathlib import Path
from tempfile import TemporaryDirectory

from youtube_investigator.config import Settings
from youtube_investigator.evidence import Chapter, Evidence, Provenance, Receipt, Segment
from youtube_investigator.ingestion import Investigator
from youtube_investigator.mcp_server import create_server
from youtube_investigator.sources import Source

CONTRACT_VERSION = 3


class FixtureSettings(Settings):
    @classmethod
    def settings_customise_sources(cls, settings_cls, init_settings, **kwargs):
        return (init_settings,)


async def rust_tool_list() -> list[dict]:
    """The advertised tool list, in the layout `src/mcp_schemas.json` embeds for the Rust server."""
    with TemporaryDirectory() as work:
        settings = FixtureSettings(
            evidence_db=Path(work) / "fixture.sqlite3",
            youtube_provider="fixture",
            mcp_profile="complete",
        )
        tools = await create_server(Investigator(settings)).list_tools()
        return [tool.model_dump(mode="json", exclude_none=True) for tool in tools]


async def export_contracts() -> dict:
    with TemporaryDirectory() as work:
        settings = FixtureSettings(
            evidence_db=Path(work) / "fixture.sqlite3",
            youtube_provider="fixture",
            mcp_profile="complete",
        )
        tools = await create_server(Investigator(settings)).list_tools()
        schemas = {}
        for tool in tools:
            if tool.outputSchema is None:
                raise ValueError(f"{tool.name} has no structured output schema")
            schemas[tool.name] = {
                "inputSchema": tool.inputSchema,
                "outputSchema": tool.outputSchema,
            }
        return {
            "contract_version": CONTRACT_VERSION,
            "profile": settings.mcp_profile,
            "tools": schemas,
            "models": {
                model.__name__: model.model_json_schema(mode="serialization")
                for model in (Segment, Chapter, Provenance, Receipt, Source, Evidence)
            },
        }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--rust-schemas",
        type=Path,
        metavar="PATH",
        help="write the tool list embedded by the Rust server (src/mcp_schemas.json) instead",
    )
    args = parser.parse_args()
    if args.rust_schemas:
        body = json.dumps(asyncio.run(rust_tool_list()), ensure_ascii=False, indent=2) + "\n"
        args.rust_schemas.write_text(body, encoding="utf-8")
    else:
        print(
            json.dumps(asyncio.run(export_contracts()), sort_keys=True, indent=2, allow_nan=False)
        )
