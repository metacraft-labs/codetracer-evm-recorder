// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

// Decoy: same basename as the real import, different body and lines.
function add1(uint256 x) pure returns (uint256) {
    uint256 unused = 999;
    return unused + x;
}
