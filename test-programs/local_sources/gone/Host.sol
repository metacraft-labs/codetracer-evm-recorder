// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import {Temp} from "./Temp.sol";

contract Host {
    uint256 internal n;

    function pay(uint256 amount) internal {
        n = amount;
    }

    function run() external {
        pay(7);
        Temp temp = new Temp();
        temp.work(5);
        pay(8);
    }
}
