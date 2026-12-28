// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract Inner {
    function boom() public pure returns (uint256) {
        uint256 n = 99;
        if (n == 99) {
            revert("boom");
        }
        return n;
    }
}

contract Main {
    Inner public inner;

    constructor() {
        inner = new Inner();
    }

    function run() public returns (uint256) {
        uint256 callerLocal = 1;
        try inner.boom() returns (uint256 v) {
            callerLocal = v;
        } catch {
            callerLocal = 2;
        }
        return callerLocal;
    }
}
