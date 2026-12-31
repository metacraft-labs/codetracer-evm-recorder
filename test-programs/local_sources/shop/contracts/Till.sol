// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract Till {
    uint256 public total;

    event Put(uint256 amount);

    function put(uint256 amount) external returns (uint256) {
        total = total + amount;
        emit Put(amount);
        return total;
    }
}
