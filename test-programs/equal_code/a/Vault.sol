// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract Vault {
    uint256 internal apples;

    constructor() {
        apples = 1;
    }

    function set(uint256 value) external {
        apples = value;
    }
}
