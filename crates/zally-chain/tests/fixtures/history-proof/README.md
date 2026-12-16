# A wallet scan across NU5

These files contain the Zinder ChainIndex proof and frontiers for Mainnet
heights 1,687,103 and 1,687,104. The first is the last Canopy block. The
second activates Orchard. Both are proven under Mainnet block 1,687,120,
whose hash is pinned in the test.

The files are byte-for-byte copies of the matching Zinder client fixtures.
The proof is a protobuf `HistoryProofResponse` without a routing pin.
The test decodes it, checks the header commitments and proof of work with
the public SDK, and binds each JSON frontier to the corresponding proven
block before handing either state to the wallet adapter.
