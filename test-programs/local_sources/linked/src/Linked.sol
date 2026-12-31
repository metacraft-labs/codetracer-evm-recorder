// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import {Doubler} from "./Doubler.sol";

contract Linked {
    uint256 public immutable start;
    uint256 public result;

    constructor(uint256 start_) {
        start = start_;
    }

    function run() external {
        result = Doubler.double(start);
    }
}
