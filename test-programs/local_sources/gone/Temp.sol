// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

/// Gone when the transaction that created it ends.
contract Temp {
    uint256 internal secret;

    function work(uint256 amount) external {
        secret = amount * 3;
        selfdestruct(payable(msg.sender));
    }
}
