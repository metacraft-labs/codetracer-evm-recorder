// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract Base {
    uint256 private total;

    function setBase(uint256 value) public {
        total = value;
    }
}

contract EqualNames is Base {
    uint256 private total;
    uint256 public last;

    function run() public {
        total = 100;
        setBase(200);
        last = total;
        last = last + 1;
    }
}
