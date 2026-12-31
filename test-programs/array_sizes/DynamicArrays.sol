// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract DynamicArrays {
    uint64[] public small;
    uint256[] public wide;
    uint256 public done;

    function run() public {
        small.push(7);
        done = 1;
        small.push(8);
        small.push(9);
        done = 2;
        small.pop();
        wide.push(5);
        wide.push(6);
        wide.pop();
        done = 3;
        try this.clear() {} catch {}
        done = 4;
        delete small;
        done = 5;
        done = 6;
    }

    function clear() external {
        delete small;
        revert("keep them");
    }
}
