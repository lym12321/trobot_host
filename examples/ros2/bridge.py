"""把 Bridge 的 PTY 模拟底盘接到 ROS 2。"""
from concurrent.futures import ThreadPoolExecutor
from threading import Event

import rclpy
from geometry_msgs.msg import Twist
from rclpy.executors import ExternalShutdownException
from sensor_msgs.msg import JointState

import trobot


def main():
    rclpy.init()
    node = rclpy.create_node("trobot_bridge", namespace="trobot_demo")
    joints = node.create_publisher(JointState, "joint_states", 1)
    try:
        with ThreadPoolExecutor(max_workers=1) as worker, trobot.Board(uid="0034002E3438511535313039", timeout=5) as board:
            if not board.wait_channel("drive", timeout=5):
                raise SystemExit("trobot_bridge: timed out waiting for drive")
            cmd = board.publisher("cmd")
            ready = Event()
            log = node.get_logger()

            def disconnected():
                ready.clear()
                reason = "trobotd disconnected" if board.status == "disconnected" else "chassis offline"
                log.warning(f"{reason}, waiting for feedback")

            def publish_drive(frame):
                if not ready.is_set():
                    ready.set()
                    log.info("chassis ready")
                msg = JointState()
                # 模拟板的 sample_us 从启动计时，这里标记 ROS 侧读到样本的时刻。
                msg.header.stamp = node.get_clock().now().to_msg()
                msg.name = ["wheel_0", "wheel_1", "wheel_2", "wheel_3"]
                msg.velocity = frame.speed
                joints.publish(msg)

            def send_cmd(msg):
                if not ready.is_set():
                    return
                try:
                    cmd.publish(vx=msg.linear.x, vy=msg.linear.y, rotate=msg.angular.z)
                except trobot.Error as error:
                    if error.code == trobot.BUSY:
                        log.warning("cmd already in use", throttle_duration_sec=1.0)
                    elif error.code not in (trobot.DISCONNECTED, trobot.OFFLINE, trobot.STALE):
                        raise

            board.on_disconnect(disconnected)
            board.on_write_failed(lambda request: log.error(f"cmd request {request} failed"))
            board.subscribe("drive", publish_drive)
            node.create_subscription(Twist, "cmd_vel", send_cmd, 1)
            spin = worker.submit(board.spin)
            rclpy.spin_until_future_complete(node, spin)
            if spin.done():
                spin.result()
    except (KeyboardInterrupt, ExternalShutdownException):
        pass
    except trobot.Error as error:
        raise SystemExit(f"trobot_bridge: {error}") from None
    finally:
        node.destroy_node()
        rclpy.try_shutdown()


if __name__ == "__main__":
    main()
