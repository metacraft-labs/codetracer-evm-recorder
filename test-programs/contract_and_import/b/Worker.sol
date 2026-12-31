// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import "../lib/Scale.sol";

contract Worker {
    uint256 public pad;
    uint256 public immutable factor;
    uint256 public immutable base;
    uint256 public scaled;

    constructor(uint256 b) {
        base = b;
        factor = 2;
    }

    function work(uint256 amount) public returns (uint256) {
        scaled = Scale.twice(amount) * factor + base;
        return scaled;
    }
}
