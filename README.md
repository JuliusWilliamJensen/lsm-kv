# lsm-kv

A small key-value store built on a log-structured merge tree, written in Rust
to learn how storage engines like LevelDB and RocksDB work.

Planned pieces, roughly in order:

- in-memory memtable
- write-ahead log
- flushing the memtable to sorted string tables (SSTables)
- reads across memtable and SSTables
- compaction
- bloom filters

Nothing here is meant for real data.

## Build

    cargo build
    cargo test

## License

MIT
