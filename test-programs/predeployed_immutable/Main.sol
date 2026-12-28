// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract Imm {
    uint256 public immutable x;

    constructor() {
        x = 42;
    }

    function get() public view returns (uint256) {
        return x;
    }
}

contract Main {
    Imm public t;

    constructor() {
        t = new Imm();
    }

    function run() public view returns (uint256) {
        return t.get();
    }
}
