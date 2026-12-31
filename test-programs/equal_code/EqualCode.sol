// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import {Vault as AppleVault} from "./a/Vault.sol";
import {Vault as BrickVault} from "./b/Vault.sol";

contract EqualCode {
    BrickVault internal early = new BrickVault();
    uint256 internal count;

    function run() external {
        AppleVault first = new AppleVault();
        BrickVault second = new BrickVault{salt: bytes32(uint256(1))}();
        first.set(10);
        second.set(20);
    }

    /// Created by the constructor, before the recorded transaction.
    function fromConstructor() external {
        early.set(30);
    }

    /// Nothing in the program says which of the two this is.
    function unknown() external {
        bytes memory code = type(AppleVault).creationCode;
        address made;
        assembly {
            made := create(0, add(code, 32), mload(code))
        }
        AppleVault(made).set(40);
    }

    function inParentheses() external {
        BrickVault third = (new BrickVault)();
        third.set(50);
    }

    /// The code of a contract that nothing names, on the storage of this one.
    function borrowed() external {
        bytes memory code = type(AppleVault).creationCode;
        address made;
        assembly {
            made := create(0, add(code, 32), mload(code))
        }
        (bool ok, ) = made.delegatecall(abi.encodeCall(AppleVault.set, (60)));
        require(ok);
        count = 1;
        count = 2;
    }
}
