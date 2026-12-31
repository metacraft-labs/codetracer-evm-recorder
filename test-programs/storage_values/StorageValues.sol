// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

/// A second contract: its constructor writes storage, `credit` adds to it,
/// and `writeThenFail` writes it and reverts.
contract Ledger {
    uint256 public total;
    uint256 public credits;

    constructor(uint256 initial) {
        total = initial;
    }

    function credit(uint256 amount) external returns (uint256) {
        credits = credits + 1;
        total = total + amount;
        return total;
    }

    function writeThenFail(uint256 value) external {
        total = value;
        credits = 99;
        revert("undone");
    }
}

/// Writes every storage shape the recorder decodes: arrays of structs,
/// packed members, values wider than 64 bits, a mapping of structs, a
/// second contract, and a call that reverts after it wrote. The last calls to
/// a `Ledger` show which of its values survived.
contract StorageValues {
    struct Position {
        uint256 shares;
        uint256 payout;
        uint128 low;
        uint128 high;
    }

    // Slots 0-1: the constructor writes them, `run` changes one element only.
    uint256[2] public seeded;
    // Slots 2-10: three structs of three slots each.
    Position[3] public positions;
    // Slot 11: the length; the elements start at keccak256(11).
    Position[] public history;
    // Slot 12.
    mapping(uint256 => Position) public byId;
    // Slot 13: three values share one slot.
    uint64 public count;
    uint128 public wide;
    bool public done;
    // Slot 14.
    uint256 public big;
    // Slot 15: four values share one slot.
    uint64[4] public small;
    // Slot 16.
    Ledger public ledger;

    event Paid(uint256 indexed index, uint256 shares, uint256 payout);
    event Finished(uint256 big, uint256 total);

    constructor() {
        seeded[0] = 11;
        seeded[1] = 22;
        ledger = new Ledger(1000);
    }

    function run() public returns (uint256) {
        seeded[1] = 23;

        uint256 sum = 0;
        for (uint256 i = 0; i < 3; i++) {
            uint256 shares = (i + 1) * 2 ** 70;
            positions[i].shares = shares;
            positions[i].payout = shares / 3;
            positions[i].low = uint128(i + 5);
            positions[i].high = uint128(i + 2 ** 100);
            sum = sum + shares;
            emit Paid(i, shares, positions[i].payout);
        }

        history.push(positions[1]);
        history.push(positions[2]);
        byId[7].payout = 70;

        count = 3;
        wide = 2 ** 90;
        done = true;
        big = type(uint256).max - sum;
        small[2] = 42;

        uint256 total = ledger.credit(sum);
        try ledger.writeThenFail(5) {
            total = 0;
        } catch {
            total = ledger.credit(1);
        }
        Ledger created = new Ledger(77);
        total = total + created.credit(3);

        emit Finished(big, total);
        return total;
    }
}
