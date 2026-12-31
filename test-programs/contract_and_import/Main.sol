// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import {Worker as FirstWorker} from "./a/Worker.sol";
import {Worker as SecondWorker} from "./b/Worker.sol";
import {Main as ImportedMain} from "./Imported/Main.sol";

contract Caller {
    FirstWorker public first;
    SecondWorker public second;
    uint256 public result;

    constructor() {
        first = new FirstWorker(100);
        second = new SecondWorker(200);
    }

    function useBoth(uint256 amount) public returns (uint256) {
        result = first.work(amount);
        result = result + second.work(amount);
        return result;
    }

    function run() public returns (uint256) {
        result = 1;
        return result;
    }
}

contract Main {
    uint256 public chosen;

    function run() public returns (uint256) {
        chosen = 10;
        return chosen;
    }
}
