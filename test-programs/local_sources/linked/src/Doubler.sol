// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

library Doubler {
    function double(uint256 value) external pure returns (uint256) {
        uint256 result = value * 2;
        return result;
    }
}
