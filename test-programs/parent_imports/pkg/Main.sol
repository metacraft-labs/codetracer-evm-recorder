// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import "../a/IERC20.sol";
import "../b/IERC20.sol";

contract Main {
    function run() public pure returns (uint256) {
        return aVal() + bVal();
    }
}
