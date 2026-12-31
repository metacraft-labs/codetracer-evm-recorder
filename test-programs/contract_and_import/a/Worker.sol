// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract Worker {
    uint256 public immutable base;
    uint256 public worked;

    constructor(uint256 b) {
        base = b;
    }

    function work(uint256 amount) public returns (uint256) {
        worked = base + amount;
        return worked;
    }
}
