// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

/// `lowS` and `highU` compile to the same instructions, and so do `ab` and
/// `cd`: with the optimizer solc keeps one of each and names only that one.
contract Merged {
    int256 private si;
    uint256 private st;

    function run() public returns (int256) {
        int256 a = lowS(-1, -2);
        uint256 b = highU(type(uint256).max, 2);
        (uint256 hi, uint256 lo) = ab(8, 9);
        (uint256 x, uint256 y) = cd(3, 4);
        st = alone(hi * 1000 + lo * 100 + x * 10 + y);
        nestedA();
        nestedB();
        return a + int256(b);
    }

    function lowS(int256 p1, int256 p2) internal returns (int256 r1) {
        unchecked {
            for (uint256 i = 0; i < 2; i++) {
                si = p1;
                si = p2;
                si = p1 + p2;
                st = 7;
                st = i;
                st = 8;
            }
        }
        r1 = p1;
    }

    function highU(uint256 v1, uint256 v2) internal returns (uint256 r2) {
        unchecked {
            for (uint256 i = 0; i < 2; i++) {
                si = int256(v1);
                si = int256(v2);
                si = int256(v1 + v2);
                st = 7;
                st = i;
                st = 8;
            }
        }
        r2 = v1;
    }

    function ab(uint256 first, uint256 second) internal returns (uint256, uint256) {
        for (uint256 i = 0; i < 2; i++) {
            st = first;
            st = second;
            st = i;
            st = 1;
            st = 2;
        }
        return (first, second);
    }

    function cd(uint256 width, uint256 height) internal returns (uint256, uint256) {
        for (uint256 i = 0; i < 2; i++) {
            st = width;
            st = height;
            st = i;
            st = 1;
            st = 2;
        }
        return (width, height);
    }

    // solc keeps the inner loop of the one it drops, though nothing reaches it.
    function nestedA() internal returns (uint256, uint256, uint256) {
        uint256 a = st + 1;
        for (uint256 i = 0; i < 0; i++) {
            for (uint256 j = 0; j < 1; j++) {
                if (a % 3 == 0) {
                    continue;
                }
                st = a;
            }
            st = 7;
        }
        return (a, 1, 2);
    }

    function nestedB() internal returns (uint256, uint256, uint256) {
        uint256 b = st + 1;
        for (uint256 k = 0; k < 0; k++) {
            for (uint256 l = 0; l < 1; l++) {
                if (b % 3 == 0) {
                    continue;
                }
                st = b;
            }
            st = 7;
        }
        return (b, 1, 2);
    }

    function alone(uint256 n) internal returns (uint256) {
        for (uint256 i = 0; i < 3; i++) {
            st = n + i;
        }
        return n + 1;
    }
}

/// Never compiled into `Merged`: has the shape of `alone`, and no code there.
library Unused {
    function sameShape(uint256 n) internal pure returns (uint256) {
        return n;
    }
}
