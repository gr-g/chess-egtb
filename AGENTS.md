# AGENTS.md

- The goal of the project is to produce a chess endgame tablebase (EGTB).
- The project is fully functional. Tables for all endgames up to 6 pieces were
  generated successfully.
- An API server is available (`bin/server.rs`) providing stats and position
  outcomes via HTTP, similarly to the Lichess tablebase API.
- The exact library interface to expose is still to be finalized.
- Keeping code simple, short and elegant has priority over finding a way to
  implement each requirement to the last bit. If it cannot be done with simple,
  short and elegant code, then perhaps it should not be done.
- Always leave AGENTS.md untouched.

See the design specifications in `README.md` for more information.

## TODO
- Visibility and public interface.
- Frontend, cloning https://syzygy-tables.info/
- Explore possibility of generating tables that store together DTC and DTM for
  the same index, not only DTC.
- General cleanup.
- Distributed generation by worker swarm with message-passing implementation
  of the update sink. Bounded streaming buffers. Per-phase barriers.
  Checkpoints to object storage.
- Further optimization ideas:
  - Fast-forward initialization if after placing n-2 pieces of the first
    position in a block there is an unblockable check?
  - Pawn-rank slicing: solve slices of pawnful `Egt`s in dependency order.
    Inject successors in already solved slices at the matching ply.
  - A generation-specific index layout.
