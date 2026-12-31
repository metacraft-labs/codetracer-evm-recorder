// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract Main {
    uint256 public imported;

    function run() public returns (uint256) {
        imported = 20;
        return imported;
    }
}
