# Restore standard profession workflows

## Why

The worker already gathered ore, herbs, and fish, but did not dispatch stock Skinning or direct item crafting. Profession selection needs to support the remaining primary options without changing learned skills.

## What Changes

- Add a shared verified recipe catalog and typed one-craft request.
- Add Skinning to the existing explicitly matched gather mission.
- Expose current profession observations and optional active training choices.
- Preserve the pinned Tentacli revision.

## Impact

Configured workers, owner-local commands, recipe and skill observations. No live deployment, bulk skill leveling, arbitrary casts, item modification, or destructive processing.
