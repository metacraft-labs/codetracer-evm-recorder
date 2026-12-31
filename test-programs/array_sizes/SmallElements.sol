// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract SmallElements {
    uint8[] internal long;
    uint8[] internal short;
    uint256 internal done;

    function run() external {
        for (uint8 i = 0; i < 100; i++) {
            long.push(i + 1);
        }
        for (uint8 i = 0; i < 5; i++) {
            short.push(i + 1);
        }
        done = 1;
        long = short;
        done = 2;
        done = 3;
    }
}
