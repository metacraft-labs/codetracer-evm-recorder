// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

/// One event that is logged, and one in a call that ends out of gas before it
/// is logged.
contract FailedEvent {
    function log(uint256 size) external {
        assembly {
            log0(0, size)
        }
    }

    function run() external {
        this.log(32);
        (bool ok, ) = address(this).call{gas: 20000}(abi.encodeCall(this.log, (1 << 24)));
        require(!ok);
    }
}
