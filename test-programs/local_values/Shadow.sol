// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

/// Locals with the names of state variables.
contract Shadow {
    uint256 public balance;
    uint256 public fee;

    function run() public returns (uint256) {
        balance = 111;
        fee = 222;
        return calc(3);
    }

    function calc(uint256 k) internal returns (uint256 balance) {
        uint256 a = k + 1;
        bump();
        uint256 fee = a * 2;
        balance = fee + 1;
        assembly {
            sstore(1, 5)
        }
        return balance;
    }

    function bump() internal {
        fee = fee + 1000;
    }
}
