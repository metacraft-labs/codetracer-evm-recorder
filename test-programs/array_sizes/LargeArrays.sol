// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract LargeArrays {
    struct Grid {
        uint256 first;
        uint8[32000] cells;
        uint256 last;
    }

    uint256[2 ** 60] public long;
    uint256[2 ** 200] public larger;
    Grid public grid;
    uint256 public done;

    function run() public {
        long[0] = 3;
        long[2 ** 60 - 1] = 4;
        larger[2 ** 70] = 5;
        grid.last = 6;
        done = 1;
        for (uint256 i = 0; i < 1500; i++) {
            grid.cells[i] = 1;
        }
        done = 2;
        done = 3;
    }
}
