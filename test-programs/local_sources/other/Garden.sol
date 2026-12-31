// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

/// Another project, with contracts of the same names and functions.
contract Shop {
    uint256 public plants;

    function run() external returns (uint256) {
        plants = plants + 1;
        return plants;
    }
}

contract Till {
    uint256 public total;

    function put(uint256 amount) external returns (uint256) {
        total = amount;
        return total;
    }
}
