// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract Values {
    uint256 internal total;

    function run() external {
        uint256 first = 3;
        uint256 second = first * 2;
        uint256 sum = add(first, second);
        for (uint256 step = 0; step < 2; step++) {
            uint256 more = add(sum, step + 20);
            total = total + more;
        }
    }

    function add(uint256 left, uint256 right) internal returns (uint256) {
        uint256 both = left + right;
        total = both;
        return both;
    }
}
