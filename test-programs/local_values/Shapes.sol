// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

contract Child {
    uint256 public stored;

    constructor(uint256 seed) {
        uint256 doubled = seed * 2;
        stored = doubled;
    }
}

/// Locals of the shapes and in the places Solidity allows.
contract Shapes {
    struct Point {
        uint256 x;
        int64 y;
        bool on;
    }

    enum Side {
        Left,
        Right
    }

    type Price is uint128;

    Point private saved;

    modifier logged(uint256 limit) {
        uint256 seen = limit + 1;
        _;
        seen = seen + 10;
    }

    function run() public returns (uint256) {
        early(5);
        early(1);
        pair();
        named(3, -8);
        wrap();
        scopes();
        loops();
        inMemory();
        references();
        twice(4);
        factorial(3);
        words();
        attempt();
        new Child(5);
        return 1;
    }

    function early(uint256 n) internal pure returns (uint256) {
        if (n > 2) {
            return n * 2;
        }
        uint256 k = n + 1;
        return k;
    }

    function pair() internal pure returns (uint256, bool) {
        return (7, true);
    }

    function named(uint8 a, int64 b) internal pure returns (int256 total, bool neg) {
        total = int256(uint256(a)) + b;
        neg = total < 0;
    }

    function wrap() internal pure returns (uint8) {
        uint8 x = 250;
        unchecked {
            x = x + 10;
        }
        return x;
    }

    function scopes() internal pure returns (uint256) {
        uint256 acc = 1;
        {
            uint256 t = 5;
            acc += t;
        }
        {
            uint256 t = 20;
            acc += t;
        }
        return acc;
    }

    function loops() internal pure returns (uint256 acc) {
        for (uint256 i = 0; i < 5; i++) {
            if (i == 1) continue;
            if (i == 3) break;
            uint256 s = i * 2;
            acc += s;
        }
    }

    function inMemory() internal view returns (uint256[] memory) {
        Point memory p;
        p.x = 7;
        p.y = -2;
        uint256[] memory xs = new uint256[](2);
        xs[1] = 9;
        string memory text = "hey";
        bytes memory raw = hex"0102";
        uint8[3] memory small = [1, 2, 3];
        uint256 sum = this.total(xs);
        small[0] = uint8(sum + bytes(text).length + raw.length);
        return xs;
    }

    function references() internal returns (uint256) {
        Point storage q = saved;
        q.x = 3;
        uint256 got = q.x;
        return got;
    }

    function total(uint256[] calldata items) external pure returns (uint256 sum) {
        for (uint256 i = 0; i < items.length; i++) {
            sum += items[i] + 1;
        }
    }

    function twice(uint256 v) internal pure logged(2) logged(v) returns (uint256) {
        uint256 w = v * 3;
        return w;
    }

    function factorial(uint256 n) internal pure returns (uint256) {
        if (n == 0) return 1;
        return n * factorial(n - 1);
    }

    function words() internal pure {
        bytes4 tag = 0x01020304;
        address who = address(0x1234);
        Side side = Side.Right;
        Price price = Price.wrap(9);
        int8 low = -128;
        low = low / 2;
        tag;
        who;
        side;
        price;
    }

    function attempt() internal view returns (uint256 kept) {
        try this.nine() returns (uint256 v) {
            kept = v;
        } catch {
            kept = 1;
        }
        try this.fails() {
            kept = 2;
        } catch Error(string memory reason) {
            kept += bytes(reason).length;
        }
    }

    function nine() external pure returns (uint256) {
        return 9;
    }

    function fails() external pure {
        revert("no");
    }
}
