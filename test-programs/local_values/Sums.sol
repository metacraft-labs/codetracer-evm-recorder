// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

/// Locals of several types, set before, inside and after a loop.
contract Sums {
    function compute() public pure returns (uint256) {
        uint256 s = 5;
        uint256 i = 0;
        while (i < 3) {
            s = s + i;
            i = i + 1;
        }
        uint256 big = 123456789012345678901234567890 * 1000000000000000000000000000000;
        big = big + s;
        int256 neg = -7;
        neg = neg * 3;
        bool flag = neg < 0;
        return flag ? s : big;
    }
}
