// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract WholeArray {
    uint256[400] internal whole;
    mapping(uint256 => uint256) internal keys;
    uint256 internal done;

    function run() external {
        for (uint256 i = 0; i < 400; i++) {
            whole[i] = i + 1;
        }
        done = 1;
        keys[0] = 7;
        keys[1] = 8;
        done = 2;
        done = 3;
    }
}
