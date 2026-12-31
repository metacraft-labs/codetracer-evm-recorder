// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

// The same code as the other Vault, on other lines and with another name for
// the variable.

contract Vault {
    uint256 internal bricks;

    constructor() {
        bricks = 1;
    }

    function set(uint256 value) external {
        bricks = value;
    }
}
