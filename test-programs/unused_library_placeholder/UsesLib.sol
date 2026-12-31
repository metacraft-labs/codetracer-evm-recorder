// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

library L {
    function f(uint256 x) public pure returns (uint256) {
        return x + 1;
    }
}

contract UsesLib {
    function ping() public pure returns (uint256) {
        return L.f(1);
    }
}
