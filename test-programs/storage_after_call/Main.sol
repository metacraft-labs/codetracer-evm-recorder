// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract Impl {
    uint256 public stored;

    function setStored(uint256 v) public {
        stored = v;
    }
}

contract Main {
    uint256 public stored;
    Impl public impl;

    function setStored(uint256 v) public {
        stored = v;
    }

    function run() public returns (uint256) {
        stored = 1;
        this.setStored(5);
        uint256 afterCall = stored;
        impl = new Impl();
        stored = 1;
        bytes memory data = abi.encodeWithSignature("setStored(uint256)", uint256(9));
        (bool ok,) = address(impl).delegatecall(data);
        require(ok, "delegatecall failed");
        uint256 afterDelegate = stored;
        return afterCall + afterDelegate;
    }
}
