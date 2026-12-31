// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract ManyKeys {
    mapping(uint256 => uint256) internal kept;
    uint256[] internal list;
    uint256 internal done;

    function run() external {
        for (uint256 i = 0; i < 256; i++) {
            kept[i] = i + 1;
        }
        done = 1;
        kept[256] = 7;
        kept[257] = 8;
        kept[256] = 9;
        done = 2;
        try this.fail() {} catch {}
        done = 3;
        list.push(5);
        list.push(6);
        done = 4;
        list.pop();
        done = 5;
        done = 6;
    }

    function fail() external {
        kept[300] = 1;
        revert("undone");
    }
}
