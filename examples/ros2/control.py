"""收到模拟板的四轮轮速后，向适配节点发送一次示例指令。"""
import time

import rclpy
from geometry_msgs.msg import Twist
from rclpy.duration import Duration
from sensor_msgs.msg import JointState


def main():
    rclpy.init()
    node = rclpy.create_node("control", namespace="trobot_demo")
    commands = node.create_publisher(Twist, "cmd_vel", 1)
    sent = False

    def on_drive(msg):
        nonlocal sent
        if not commands.get_subscription_count():
            return
        node.get_logger().info(f"wheel speeds: {list(msg.velocity)}")
        cmd = Twist()
        cmd.linear.x = 1.0
        cmd.angular.z = -0.5
        commands.publish(cmd)
        sent = True

    node.create_subscription(JointState, "joint_states", on_drive, 1)
    try:
        deadline = time.monotonic() + 5
        while not sent:
            if time.monotonic() >= deadline:
                raise SystemExit("timed out waiting for the bridge and wheel speeds")
            rclpy.spin_once(node, timeout_sec=0.1)
        if not commands.wait_for_all_acked(Duration(seconds=1)):
            raise SystemExit("cmd_vel was not acknowledged by ROS 2")
    finally:
        node.destroy_node()
        rclpy.try_shutdown()


if __name__ == "__main__":
    main()
